use valence::prelude::*;
use valence::privacy_policies::common::{AUTHENTICATED, SYSTEM_ONLY};

valence_schema! {
    NotificationPhoneQuota {
        repository: "https://github.com/unified-field-dev/uf-notifications",
        table: "notification_phone_quota",
        version: "0.1.0",
        database: crate::embedded_surreal::DEFAULT_STORAGE,
        description: "How many verification codes went to one phone number on one UTC day, keyed by a keyed hash of the number",

        // Holds no number and no account: the id is an HMAC of the number
        // under the host's verification key, plus the day.
        privacy: { gdpr_compliant: true },

        policies: {
            // Whoever asks for a code counts it against the number, as
            // themselves; nothing elevates. Any signed-in account may read and
            // bump a counter because it can't tell which number a row is for.
            // The retention job (System) deletes past days.
            read:   { allow: [AUTHENTICATED] },
            create: { allow: [AUTHENTICATED] },
            update: { allow: [AUTHENTICATED] },
            delete: { allow: [SYSTEM_ONLY] },
        },

        fields: [
            // `<hex HMAC of the number>:<YYYY-MM-DD>`.
            id: {
                r#type: FieldType::String,
                primary_key: true,
                required: true,
            },
            // UTC day, `YYYY-MM-DD`.
            day: {
                r#type: FieldType::String,
                required: true,
            },
            count: {
                r#type: FieldType::Integer,
                required: true,
            },
            updated_at: {
                r#type: FieldType::Datetime,
                required: true,
            }
        ],
    }
}
