# Security Policy

## Supported versions

Security fixes are accepted against the latest published `0.3.x` line of this
repository's crates (`uf-notifications-core`, `uf-notifications-api`). The
Orbital UI crate (`uf-notifications`) ships from unified-field-product.

## Reporting a vulnerability

Please **do not** open a public GitHub issue for security-sensitive reports.

Prefer one of the following:

1. **GitHub Security Advisories** — use
   [Report a vulnerability](https://github.com/unified-field-dev/uf-notifications/security/advisories/new)
   on this repository when available.
2. Contact the maintainers privately via the repository owner listed at
   https://github.com/unified-field-dev/uf-notifications.

Include:

- a description of the issue and its impact
- steps to reproduce or a proof of concept when possible
- affected crate names and versions

We will acknowledge receipt as soon as practical and coordinate a fix and
disclosure timeline with you.

## Scope

In scope: vulnerabilities in this repository's crates and documentation that
could cause unsafe production defaults, plus CI/supply-chain issues in this
repository.

Out of scope: vulnerabilities solely in third-party dependencies unless this
project mishandles them in a security-relevant way.

## Inbox notes

- **Create** allows Valence `SYSTEM_ONLY` (jobs, seeds) and
  `SCOPED_NOTIFICATION_CREATE`, which runs as the sending actor with no System
  elevation. `send_notification` records the acting Valence's actor as
  `sender`; callers never pass one. Every non-System create needs `sender` to
  name the actor (a service user passes only when the sender is that service
  user). `sender` is optional in the schema because System rows have none, so
  the policy enforces it. Then, for a row with a `subject` (`table:id`), both
  checks must pass:
  1. The actor can read `subject` under its own privacy.
  2. The recipient is in the subject's audience, answered by the check
     registered for the subject's table (and optionally the notification kind).
     With no check registered for that table, only a notification to the actor
     itself is allowed; every other recipient is refused.
- **Audience checks** answer yes or no for one recipient. They run with the
  caller's Valence, must not elevate to System, and must never return or log
  the audience list. An error from a check denies the create. The policy reads
  checks from the `NotificationAudiences` registry installed on the acting
  Valence as an extension (`NotificationAudiences::install`), so a host decides
  which registry applies when it builds Valence. A host that wants
  `register_notification_audience(table, kind, check)` to apply installs
  `NotificationAudiences::shared()`. A Valence with no installed registry is
  fail-closed: only a notification to the actor itself passes. A later
  registration for the same table and kind replaces the earlier one and logs a
  `warn`.
- **No subject:** a non-System row without a `subject` is allowed only when
  the recipient is the actor (a note to yourself). Any other recipient is
  refused.
- **System-started senders** such as Chronon scripts and Catalyst rule actions
  (`cx-notify-action`) still create as System. That is the job's own actor, not
  a mid-request elevation. Delete stays `SYSTEM_ONLY`, and there is still no
  production session create server function.
- **Read and mark-read/unread** are `OWNER_BY_USER_FIELD` plus a Higgs session
  on the `#[server]` paths. A guessed notification UUID must not leak another
  user's row.
- **Email and text delivery** runs in a Boson task (`notifications.deliver`)
  and, for quiet hours, a Chronon run-once job (`notifications.deliver_later`),
  both as the service actor `ServiceUser { service_name: "svc:notifications" }`.
  `send_notification` enqueues the task with that actor because the sender
  can't read the recipient's preferences, and System would be a mid-request
  elevation. `NOTIFICATION_DELIVERY` admits only that service name: read on
  `notification`, `notification_preference`, `notification_settings` and
  `notification_contact`, and update on `notification` for the delivery
  fields. It never creates or deletes notifications. Hosts must not let
  request input choose the actor JSON of a Boson task.
- **Digest and retention** (`notifications.digest`, `notifications.retention`)
  are Chronon default jobs the host registers with a System Valence. They read
  settings, preferences and contacts and delete old rows under `SYSTEM_ONLY`
  as the job's own actor.
- **Phone verification** stores only an HMAC-SHA256 of the 6-digit code,
  keyed with the host's verification key, on the owner-only
  `notification_contact` row, with a 10-minute expiry, 5 tries and one code a
  minute. Reading the row without the key doesn't let anyone test codes
  offline. Server functions never return the row. Each account gets at most 5
  codes and each number at most 3 per UTC day, so one account can't text
  numbers without limit. The per-number count lives in
  `notification_phone_quota` under an HMAC of the number, never the number.
- The delivery actor can't rewrite a notification's kind, title, message,
  url, data, subject or creation time: those fields of `notification` carry
  an owner-only field update rule. `user` and `sender` don't yet, because
  Valence's field update check sees record links as changed on every write. Boson factories built with
  `router_config_reject_external_system` refuse `ServiceUser` actor JSON,
  `svc:notifications` included, on external enqueue paths.
- **`dev-tools`** compiles `create_test_notification`. Leave that feature off
  of `default`, `ssr`, and `hydrate`. Production hosts must not enable it.
- Action URLs are same-origin relative paths (`sanitize_notification_url`).
  List/page `limit` is capped; count queries load at most 500 rows.
- Photon topic `user.notifications` is keyed by recipient; the unread badge
  WebSocket uses `auth = "user"`.
