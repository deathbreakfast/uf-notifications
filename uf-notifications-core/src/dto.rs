//! Client wire shape and relative-time formatting.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{sanitize_notification_url, Notification};

/// DTO for notification API responses (serialized to client).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationDto {
    /// Notification's unique id.
    pub notification_id: Uuid,
    /// Notification title.
    pub title: String,
    /// Notification body text.
    pub message: String,
    /// Human-friendly relative time (e.g. `"5m ago"`), computed at read time by
    /// [`notification_to_dto`] against the server clock. Kept for current clients;
    /// new UI should render [`Self::created_at_rfc3339`] instead.
    pub created_at: String,
    /// When the notification was created, as an RFC 3339 UTC string (for Orbital's
    /// `Timestamp`). Empty when the payload came from a server that predates the field.
    #[serde(default)]
    pub created_at_rfc3339: String,
    /// Optional link the client should navigate to when the notification is clicked.
    pub url: Option<String>,
    /// Whether the recipient has marked this notification as read.
    pub is_read: bool,
    /// The stored kind, for example `magnon.assigned`; `None` when empty.
    pub kind_id: Option<String>,
    /// The kind's label from the [kind registry](mod@crate::kinds); `None` for an
    /// unregistered kind.
    pub kind_label: Option<String>,
    /// The sending app's id from the kind registry; `None` for an unregistered kind.
    pub app_id: Option<String>,
    /// Whether the kind asks the reader to act; `false` for an unregistered kind.
    pub asks_action: bool,
}

pub(crate) fn format_relative_time(dt: &DateTime<Utc>) -> String {
    let now = Utc::now();
    let duration = now.signed_duration_since(*dt);

    if duration.num_minutes() < 1 {
        return "just now".to_string();
    }
    if duration.num_minutes() < 60 {
        return format!("{}m ago", duration.num_minutes());
    }
    if duration.num_hours() < 24 {
        return format!("{}h ago", duration.num_hours());
    }
    format!("{}d ago", duration.num_days())
}

/// Convert a persisted [`Notification`] into the client-facing [`NotificationDto`], computing
/// a human-friendly relative timestamp from `created_at` and carrying the instant itself as
/// RFC 3339.
///
/// # Examples
///
/// ```rust,no_run
/// use chrono::Utc;
/// use uf_notifications_core::{notification_to_dto, Notification};
/// use valence::RecordId;
///
/// let user = RecordId::new("user", "alice");
/// let notification = Notification::new(
///     user,
///     "general".into(),
///     "Title".into(),
///     "Message".into(),
///     Some("/inbox".into()),
///     None,
///     None,
///     Utc::now(),
///     None,
///     None,
///     None,
///     None,
///     None,
/// )
/// .expect("valid notification");
///
/// let dto = notification_to_dto(&notification);
/// assert_eq!(dto.title, "Title");
/// assert_eq!(dto.url.as_deref(), Some("/inbox"));
/// assert!(!dto.is_read);
/// ```
pub fn notification_to_dto(n: &Notification) -> NotificationDto {
    let notification_id = n
        .id()
        .and_then(|thing| {
            let s = thing.to_string();
            s.split(':').next_back().and_then(|id| {
                let trimmed = id.trim_matches(|c| c == '⟨' || c == '⟩');
                Uuid::parse_str(trimmed).ok()
            })
        })
        .unwrap_or_default();
    let stored_kind = n.kind();
    let registered = crate::kinds::kind(stored_kind);

    NotificationDto {
        notification_id,
        title: n.title().clone(),
        message: n.message().clone(),
        created_at: format_relative_time(n.created_at()),
        created_at_rfc3339: n.created_at().to_rfc3339(),
        url: sanitize_notification_url(n.url().cloned()),
        is_read: n.read_at().is_some(),
        kind_id: (!stored_kind.is_empty()).then(|| stored_kind.clone()),
        kind_label: registered.map(|k| k.label.to_string()),
        app_id: registered.map(|k| k.app.to_string()),
        asks_action: registered.is_some_and(|k| k.asks_action),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    #[test]
    fn format_relative_time_buckets() {
        let now = Utc::now();
        assert_eq!(format_relative_time(&now), "just now");
        assert_eq!(
            format_relative_time(&(now - Duration::minutes(5))),
            "5m ago"
        );
        assert_eq!(format_relative_time(&(now - Duration::hours(3))), "3h ago");
        assert_eq!(format_relative_time(&(now - Duration::days(2))), "2d ago");
    }

    #[test]
    fn notification_to_dto_maps_fields_and_read_flag() {
        let user = valence::RecordId::new("user", "alice");
        let created = Utc::now() - Duration::minutes(12);
        let notification = Notification::new(
            user,
            "leaderboard".into(),
            "Title".into(),
            "Message".into(),
            Some("/high-scores".into()),
            None,
            None,
            created,
            None,
            None,
            None,
            None,
            None,
        )
        .expect("Notification::new");

        let dto = notification_to_dto(&notification);
        assert_eq!(dto.title, "Title");
        assert_eq!(dto.message, "Message");
        assert_eq!(dto.url.as_deref(), Some("/high-scores"));
        assert!(!dto.is_read);
        assert_eq!(dto.created_at, "12m ago");
        assert_eq!(dto.created_at_rfc3339, created.to_rfc3339());
        let parsed = DateTime::parse_from_rfc3339(&dto.created_at_rfc3339)
            .expect("created_at_rfc3339 parses");
        assert_eq!(parsed.with_timezone(&Utc), created);
        assert_eq!(dto.kind_id.as_deref(), Some("leaderboard"));
        assert_eq!(dto.kind_label, None, "unregistered kind has no label");
        assert_eq!(dto.app_id, None);
        assert!(!dto.asks_action);
    }

    #[test]
    fn dto_without_created_at_rfc3339_deserializes() {
        let json = r#"{
            "notification_id": "00000000-0000-0000-0000-000000000000",
            "title": "Title",
            "message": "Message",
            "created_at": "5m ago",
            "url": null,
            "is_read": false,
            "kind_id": null,
            "kind_label": null,
            "app_id": null,
            "asks_action": false
        }"#;
        let dto: NotificationDto = serde_json::from_str(json).expect("older payload");
        assert_eq!(dto.created_at, "5m ago");
        assert_eq!(dto.created_at_rfc3339, "");
    }

    #[test]
    fn notification_to_dto_strips_unsafe_url() {
        let user = valence::RecordId::new("user", "alice");
        let notification = Notification::new(
            user,
            "general".into(),
            "Title".into(),
            "Message".into(),
            Some("//evil.example/phish".into()),
            None,
            None,
            Utc::now(),
            None,
            None,
            None,
            None,
            None,
        )
        .expect("Notification::new");

        let dto = notification_to_dto(&notification);
        assert_eq!(dto.url, None);
    }

    #[test]
    fn notification_to_dto_strips_backslash_and_url_smuggle_sad() {
        let user = valence::RecordId::new("user", "alice");
        for bad in [
            "/\\evil.example",
            "/https://evil.example",
            "/\tevil.example",
        ] {
            let notification = Notification::new(
                user.clone(),
                "general".into(),
                "Title".into(),
                "Message".into(),
                Some(bad.into()),
                None,
                None,
                Utc::now(),
                None,
                None,
                None,
                None,
                None,
            )
            .expect("Notification::new");
            let dto = notification_to_dto(&notification);
            assert_eq!(dto.url, None, "expected strip for `{bad}`");
        }
    }

    #[test]
    fn notification_to_dto_marks_read_when_read_at_set_happy_path() {
        let user = valence::RecordId::new("user", "alice");
        let created = Utc::now() - Duration::minutes(3);
        let read_at = Utc::now() - Duration::minutes(1);
        let notification = Notification::new(
            user,
            "general".into(),
            "Title".into(),
            "Message".into(),
            Some("/inbox".into()),
            None,
            Some(read_at),
            created,
            None,
            None,
            None,
            None,
            None,
        )
        .expect("Notification::new");

        let dto = notification_to_dto(&notification);
        assert!(dto.is_read);
        assert_eq!(dto.created_at, "3m ago");
        assert_eq!(dto.url.as_deref(), Some("/inbox"));
    }
}
