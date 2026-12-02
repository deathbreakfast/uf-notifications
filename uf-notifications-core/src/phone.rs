//! Phone number verification for text notifications.
//!
//! [`start_phone_verification`] texts a 6-digit code to a number through the
//! host's Text channel and keeps only an HMAC-SHA256 of it, keyed with the
//! host's [verification key](NotificationChannels::with_verification_key),
//! for 10 minutes and at most [`MAX_CODE_TRIES`] tries. Without the key,
//! someone who can read the stored hash can't test the million possible
//! codes offline. [`confirm_phone_verification`]
//! checks the code and, when it matches, stores the number as verified on the
//! person's [`NotificationContact`](crate::NotificationContact) row. That row
//! is owner-only and deleted with the account. Both run as the signed-in
//! person; nothing here elevates.
//!
//! Texts cost the host money, so each account gets at most
//! [`MAX_CODES_PER_USER_PER_DAY`] codes and each number at most
//! [`MAX_CODES_PER_NUMBER_PER_DAY`] per UTC day, across every account. The
//! per-number count lives in [`NotificationPhoneQuota`], keyed by an HMAC of
//! the number so the table never holds the number itself.

use chrono::{DateTime, Duration, Utc};
use hmac::{Hmac, Mac};
use rand::Rng;
use sha2::Sha256;
use valence::{Model, RecordId, Valence};

use crate::channels::{
    ChannelError, ChannelKind, Contact, NotificationChannels, OutgoingNotification,
    PHONE_CODE_KIND_ID,
};
use crate::generated::{NotificationContact, NotificationPhoneQuota};

/// How long a code stays valid.
pub const CODE_TTL_MINUTES: i64 = 10;
/// Wrong codes allowed before the code is refused; start again for a new one.
pub const MAX_CODE_TRIES: i64 = 5;
/// Shortest gap between two codes sent to the same person.
pub const RESEND_AFTER_SECONDS: i64 = 60;
/// Codes one account may be sent per UTC day.
pub const MAX_CODES_PER_USER_PER_DAY: i64 = 5;
/// Codes one number may be sent per UTC day, across every account.
pub const MAX_CODES_PER_NUMBER_PER_DAY: i64 = 3;

/// Why phone verification failed.
#[derive(Debug)]
pub enum PhoneVerificationError {
    /// The number is not E.164 (`+` and 8 to 15 digits).
    InvalidNumber,
    /// The host installed no Text channel, or no verification key.
    TextNotConfigured,
    /// A code went out less than [`RESEND_AFTER_SECONDS`] ago.
    TooSoon,
    /// This account was sent [`MAX_CODES_PER_USER_PER_DAY`] codes today.
    DailyLimit,
    /// This number was sent [`MAX_CODES_PER_NUMBER_PER_DAY`] codes today.
    NumberDailyLimit,
    /// There is no code waiting; start verification first.
    NoPendingCode,
    /// The code is older than [`CODE_TTL_MINUTES`].
    Expired,
    /// The code does not match.
    WrongCode,
    /// [`MAX_CODE_TRIES`] wrong codes were entered.
    TooManyTries,
    /// The Text channel could not send the code.
    Send(ChannelError),
    /// Valence refused or failed the read or write.
    Store(valence::Error),
}

impl std::fmt::Display for PhoneVerificationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidNumber => write!(f, "invalid phone number"),
            Self::TextNotConfigured => write!(f, "text messages are not available"),
            Self::TooSoon => write!(f, "a code was sent less than a minute ago"),
            Self::DailyLimit => write!(f, "daily verification code limit reached for this account"),
            Self::NumberDailyLimit => {
                write!(f, "daily verification code limit reached for this number")
            }
            Self::NoPendingCode => write!(f, "no verification code is waiting"),
            Self::Expired => write!(f, "verification code expired"),
            Self::WrongCode => write!(f, "wrong verification code"),
            Self::TooManyTries => write!(f, "too many wrong codes"),
            Self::Send(err) => write!(f, "send verification code: {err}"),
            Self::Store(err) => write!(f, "notification contact store: {err}"),
        }
    }
}

impl std::error::Error for PhoneVerificationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Send(err) => Some(err),
            Self::Store(err) => Some(err),
            _ => None,
        }
    }
}

impl From<valence::Error> for PhoneVerificationError {
    fn from(err: valence::Error) -> Self {
        Self::Store(err)
    }
}

/// `number` without spaces, dashes, dots or parentheses, when it is E.164:
/// `+`, a non-zero digit, then 7 to 14 more digits.
pub fn normalize_phone(number: &str) -> Option<String> {
    let n: String = number
        .chars()
        .filter(|c| !matches!(c, ' ' | '-' | '.' | '(' | ')'))
        .collect();
    let digits = n.strip_prefix('+')?;
    let ok = (8..=15).contains(&digits.len())
        && digits.bytes().all(|b| b.is_ascii_digit())
        && !digits.starts_with('0');
    ok.then_some(n)
}

/// Hex HMAC-SHA256 of `parts` joined by `:`, keyed with `key`.
fn keyed_hash(key: &[u8], parts: &[&str]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes a key of any length");
    for (i, part) in parts.iter().enumerate() {
        if i > 0 {
            mac.update(b":");
        }
        mac.update(part.as_bytes());
    }
    hex::encode(mac.finalize().into_bytes())
}

fn hash_code(key: &[u8], salt: &str, code: &str) -> String {
    keyed_hash(key, &["code", salt, code])
}

/// [`NotificationPhoneQuota`] id for `number` on `day`.
fn quota_id(key: &[u8], number: &str, day: &str) -> String {
    format!("{}:{day}", keyed_hash(key, &["number", number]))
}

fn utc_day(now: DateTime<Utc>) -> String {
    now.format("%Y-%m-%d").to_string()
}

/// The host's verification key, when it installed a Text channel and a key.
fn verification_key(valence: &Valence) -> Option<Vec<u8>> {
    NotificationChannels::get(valence).and_then(|c| c.verification_key().map(<[u8]>::to_vec))
}

/// Compare without stopping at the first difference.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

async fn load(valence: &Valence, user: &RecordId) -> valence::Result<Option<NotificationContact>> {
    match NotificationContact::get(user.id(), valence, valence::use_!(r"When **notification delivery** sends a text, and on the **notification preferences page** when someone adds a phone number, we **read Notification Contact** to find that person's verified number or the code waiting for it. Only that person and the notification delivery service read the row.")).await {
        Err(valence::Error::Privacy(_)) => Ok(None),
        other => other,
    }
}

/// The phone `user` verified here, if any, read as the actor on `valence`.
/// A row the actor may not read counts as none.
pub(crate) async fn verified_phone(
    valence: &Valence,
    user: &RecordId,
) -> valence::Result<Option<String>> {
    Ok(load(valence, user).await?.and_then(|row| {
        row.phone_verified_at()
            .is_some()
            .then(|| row.phone().cloned())
            .flatten()
    }))
}

// Mirrors `NotificationContact::new` (one argument per column) so the three
// call sites read as named rows.
#[allow(clippy::too_many_arguments)]
fn contact_row(
    user: &RecordId,
    phone: Option<String>,
    phone_verified_at: Option<DateTime<Utc>>,
    pending_phone: Option<String>,
    code_hash: Option<String>,
    code_salt: Option<String>,
    code_expires_at: Option<DateTime<Utc>>,
    codes_sent: (Option<String>, Option<i64>),
    code_tries: i64,
    now: DateTime<Utc>,
) -> valence::Result<NotificationContact> {
    NotificationContact::new(
        user.clone(),
        phone,
        phone_verified_at,
        pending_phone,
        code_hash,
        code_salt,
        code_expires_at,
        codes_sent.0,
        codes_sent.1,
        code_tries,
        now,
    )
}

/// The row's `(codes_sent_day, codes_sent_count)`, carried over unchanged.
fn codes_sent(row: &NotificationContact) -> (Option<String>, Option<i64>) {
    (
        row.codes_sent_day().cloned(),
        row.codes_sent_count().copied(),
    )
}

async fn save(valence: &Valence, user: &RecordId, row: NotificationContact) -> valence::Result<()> {
    NotificationContact::upsert(user.id(), row, valence, valence::use_!(r"On the **notification preferences page**, when someone adds or confirms a phone number, we **save Notification Contact** with the code waiting for it or the verified number, so **notification delivery** can text them. Only that person writes the row.")).await?;
    Ok(())
}

/// Codes already sent to `number` on `day`, read as the person asking.
async fn number_sent_today(valence: &Valence, quota_id: &str) -> valence::Result<i64> {
    let row = NotificationPhoneQuota::get(quota_id, valence, valence::use_!(r"On the **notification preferences page**, when someone asks for a phone verification code, we **read Notification Phone Quota** to see how many codes that number got today, so one number can't be texted without limit. The row holds a keyed hash of the number, never the number.")).await?;
    Ok(row.map_or(0, |r| *r.count()))
}

/// Record one more code sent to the number behind `quota_id` on `day`.
async fn count_number_send(
    valence: &Valence,
    quota_id: &str,
    day: &str,
    count: i64,
    now: DateTime<Utc>,
) -> valence::Result<()> {
    let row = NotificationPhoneQuota::new(day.to_string(), count, now)?;
    NotificationPhoneQuota::upsert(quota_id, row, valence, valence::use_!(r"On the **notification preferences page**, after a phone verification code is sent, we **save Notification Phone Quota** with that number's count for today, so one number can't be texted without limit. The row holds a keyed hash of the number, never the number.")).await?;
    Ok(())
}

/// Text a 6-digit code to `number` and keep its hash for 10 minutes.
///
/// Runs as `user` on `valence`. A verified number already on file stays in
/// use until the new one is confirmed.
///
/// # Errors
///
/// [`PhoneVerificationError::InvalidNumber`],
/// [`TextNotConfigured`](PhoneVerificationError::TextNotConfigured),
/// [`TooSoon`](PhoneVerificationError::TooSoon),
/// [`DailyLimit`](PhoneVerificationError::DailyLimit),
/// [`NumberDailyLimit`](PhoneVerificationError::NumberDailyLimit),
/// [`Send`](PhoneVerificationError::Send) or
/// [`Store`](PhoneVerificationError::Store).
pub async fn start_phone_verification(
    valence: &Valence,
    user: &RecordId,
    number: &str,
) -> Result<(), PhoneVerificationError> {
    start_phone_verification_at(valence, user, number, Utc::now()).await
}

/// [`start_phone_verification`] with an explicit clock.
///
/// # Errors
///
/// Same as [`start_phone_verification`].
pub async fn start_phone_verification_at(
    valence: &Valence,
    user: &RecordId,
    number: &str,
    now: DateTime<Utc>,
) -> Result<(), PhoneVerificationError> {
    let number = normalize_phone(number).ok_or(PhoneVerificationError::InvalidNumber)?;
    let channel = NotificationChannels::get(valence)
        .and_then(|c| c.channel(ChannelKind::Text).cloned())
        .ok_or(PhoneVerificationError::TextNotConfigured)?;
    let key = verification_key(valence).ok_or(PhoneVerificationError::TextNotConfigured)?;
    let existing = load(valence, user).await?;
    if let Some(sent_at) = existing
        .as_ref()
        .and_then(|r| r.code_expires_at().copied())
        .map(|exp| exp - Duration::minutes(CODE_TTL_MINUTES))
    {
        if now < sent_at + Duration::seconds(RESEND_AFTER_SECONDS) {
            return Err(PhoneVerificationError::TooSoon);
        }
    }

    let day = utc_day(now);
    let user_sent_today = existing
        .as_ref()
        .filter(|r| r.codes_sent_day() == Some(&day))
        .and_then(|r| r.codes_sent_count().copied())
        .unwrap_or(0);
    if user_sent_today >= MAX_CODES_PER_USER_PER_DAY {
        return Err(PhoneVerificationError::DailyLimit);
    }
    let quota_id = quota_id(&key, &number, &day);
    let number_sent = number_sent_today(valence, &quota_id).await?;
    if number_sent >= MAX_CODES_PER_NUMBER_PER_DAY {
        return Err(PhoneVerificationError::NumberDailyLimit);
    }

    let (code, salt) = {
        let mut rng = rand::thread_rng();
        let code = format!("{:06}", rng.gen_range(0..1_000_000u32));
        let salt: [u8; 16] = rng.gen();
        (code, hex::encode(salt))
    };
    channel
        .deliver(
            &Contact::Phone(number.clone()),
            &OutgoingNotification {
                title: "Verification code".into(),
                message: format!(
                    "Your verification code is {code}. It expires in {CODE_TTL_MINUTES} minutes."
                ),
                url: None,
                kind_id: PHONE_CODE_KIND_ID.into(),
                notification_id: None,
            },
        )
        .await
        .map_err(PhoneVerificationError::Send)?;
    count_number_send(valence, &quota_id, &day, number_sent + 1, now).await?;

    let (phone, verified_at) = existing.as_ref().map_or((None, None), |r| {
        (r.phone().cloned(), r.phone_verified_at().copied())
    });
    let row = contact_row(
        user,
        phone,
        verified_at,
        Some(number),
        Some(hash_code(&key, &salt, &code)),
        Some(salt),
        Some(now + Duration::minutes(CODE_TTL_MINUTES)),
        (Some(day), Some(user_sent_today + 1)),
        0,
        now,
    )?;
    save(valence, user, row).await?;
    Ok(())
}

/// Check `code` and, when it matches, store the pending number as verified.
///
/// Runs as `user` on `valence`. Each wrong code counts a try; after
/// [`MAX_CODE_TRIES`] the code is refused even when right.
///
/// # Errors
///
/// [`PhoneVerificationError::TextNotConfigured`],
/// [`NoPendingCode`](PhoneVerificationError::NoPendingCode),
/// [`Expired`](PhoneVerificationError::Expired),
/// [`WrongCode`](PhoneVerificationError::WrongCode),
/// [`TooManyTries`](PhoneVerificationError::TooManyTries) or
/// [`Store`](PhoneVerificationError::Store).
pub async fn confirm_phone_verification(
    valence: &Valence,
    user: &RecordId,
    code: &str,
) -> Result<(), PhoneVerificationError> {
    confirm_phone_verification_at(valence, user, code, Utc::now()).await
}

/// [`confirm_phone_verification`] with an explicit clock.
///
/// # Errors
///
/// Same as [`confirm_phone_verification`].
pub async fn confirm_phone_verification_at(
    valence: &Valence,
    user: &RecordId,
    code: &str,
    now: DateTime<Utc>,
) -> Result<(), PhoneVerificationError> {
    let key = verification_key(valence).ok_or(PhoneVerificationError::TextNotConfigured)?;
    let row = load(valence, user)
        .await?
        .ok_or(PhoneVerificationError::NoPendingCode)?;
    let (Some(pending), Some(hash), Some(salt), Some(expires_at)) = (
        row.pending_phone().cloned(),
        row.code_hash().cloned(),
        row.code_salt().cloned(),
        row.code_expires_at().copied(),
    ) else {
        return Err(PhoneVerificationError::NoPendingCode);
    };
    let tries = *row.code_tries();
    if tries >= MAX_CODE_TRIES {
        return Err(PhoneVerificationError::TooManyTries);
    }
    if now >= expires_at {
        return Err(PhoneVerificationError::Expired);
    }

    if !same(&hash_code(&key, &salt, code.trim()), &hash) {
        let updated = contact_row(
            user,
            row.phone().cloned(),
            row.phone_verified_at().copied(),
            Some(pending),
            Some(hash),
            Some(salt),
            Some(expires_at),
            codes_sent(&row),
            tries + 1,
            now,
        )?;
        save(valence, user, updated).await?;
        return Err(if tries + 1 >= MAX_CODE_TRIES {
            PhoneVerificationError::TooManyTries
        } else {
            PhoneVerificationError::WrongCode
        });
    }

    let verified = contact_row(
        user,
        Some(pending),
        Some(now),
        None,
        None,
        None,
        None,
        codes_sent(&row),
        0,
        now,
    )?;
    save(valence, user, verified).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_phone_accepts_e164_and_strips_punctuation() {
        assert_eq!(
            normalize_phone("+1 (555) 123-4567").as_deref(),
            Some("+15551234567")
        );
        assert_eq!(
            normalize_phone("+353861234567").as_deref(),
            Some("+353861234567")
        );
    }

    #[test]
    fn normalize_phone_rejects_junk() {
        for bad in [
            "5551234567",
            "+0123456789",
            "+1234",
            "+1234567890123456",
            "+1555abc4567",
            "",
        ] {
            assert_eq!(normalize_phone(bad), None, "{bad}");
        }
    }

    #[test]
    fn hash_code_depends_on_key_salt_and_code() {
        let a = hash_code(b"k1", "s1", "123456");
        assert_eq!(a.len(), 64);
        assert_ne!(a, hash_code(b"k2", "s1", "123456"));
        assert_ne!(a, hash_code(b"k1", "s2", "123456"));
        assert_ne!(a, hash_code(b"k1", "s1", "123457"));
        assert!(same(&a, &hash_code(b"k1", "s1", "123456")));
        assert!(!same(&a, "short"));
    }

    #[test]
    fn hash_code_is_not_the_unkeyed_sha256() {
        use sha2::Digest as _;
        let plain = hex::encode(Sha256::digest(b"s1:123456"));
        assert_ne!(hash_code(b"k1", "s1", "123456"), plain);
    }

    #[test]
    fn quota_id_hides_the_number_and_changes_daily() {
        let id = quota_id(b"k1", "+15551234567", "2026-03-02");
        assert!(!id.contains("5551234567"));
        assert!(id.ends_with(":2026-03-02"));
        assert_ne!(id, quota_id(b"k1", "+15551234567", "2026-03-03"));
        assert_ne!(id, quota_id(b"k2", "+15551234567", "2026-03-02"));
        assert_ne!(id, quota_id(b"k1", "+15551234568", "2026-03-02"));
    }
}
