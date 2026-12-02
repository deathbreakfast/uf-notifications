//! Runtime schema registration for notifications.
//!
//! Model schemas are registered by codegen (`OUT_DIR/generated_models.rs`). Including
//! `*_valence_schema.rs` here would submit a second [`valence::SchemaMetadataInit`]
//! and panic in [`valence::SchemaRegistry`].
//!
//! Schemas in `schemas/`: `Notification`, `NotificationPreference` (one row per kind a
//! person changed), `NotificationSettings` (one row per person) and
//! `NotificationContact` (a verified phone and any pending code, one row per
//! person). The last three are owner-written, readable by System jobs and the
//! delivery service actor, and cascade-delete with the user.
//! `NotificationPhoneQuota` counts verification codes per phone number per UTC
//! day under a keyed hash of the number; the retention job deletes past days.
