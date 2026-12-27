//! Valence-injected notification query/mark helpers (testable without Higgs Owner).
//!
//! `#[server]` wrappers in [`crate::read`] / [`crate::write`] call these after
//! [`crate::ssr_support::require_auth_user`], then map [`NotificationOpsError`]
//! to opaque [`leptos::prelude::ServerFnError`] via
//! [`crate::ssr_support::map_ops_err`].
//!
//! # Paging
//!
//! [`unread_page_for_request`] and [`notifications_page_for_request`] order rows
//! newest first (`created_at`, then `id`, both descending) and take one of two paths:
//!
//! - **Cursor**: the request's [`PageRequest::cursor`] decodes for this user, list,
//!   read filter and search. The read resumes at the raw Valence row the previous
//!   page stopped at ([`valence::QueryStats::resume`]), so a deep page reads about
//!   one page of rows instead of every row before it. `offset` is ignored and
//!   `total_count` is `None`.
//! - **Offset**: no cursor, or one from another query, user or filter, or a
//!   garbage token. The read skips `offset` readable rows as before, and the
//!   first page (`offset == 0`) carries a capped `total_count`.
//!
//! A cursor page or first page (`offset == 0`) with more rows after it returns
//! [`Page::next_cursor`], holding the raw position of the next page's first
//! row, so a client that sends the cursor back moves onto the cursor path
//! after page one. A deeper offset page may return none, and the client then
//! keeps paging by offset. A cursor grants nothing: Valence still applies read
//! privacy to every row it returns.
//!
//! Rows created or marked read between pages shift raw positions the same way
//! they shift offsets, so a row can repeat or be skipped across pages.

use chrono::{DateTime, Utc};
use orbital_paging::{Page, PageCursor, PageRequest};
use tracing::Instrument;
use uf_notifications_core::generated::NotificationQuery;
use uuid::Uuid;
use valence::{
    DateTimePredicate, Model, RecordId, RecordPredicate, SortDirection, StringPredicate, Valence,
    MAX_QUERY_OFFSET,
};

use crate::{
    cap_notification_count, clamp_notification_page_limit, notification_to_dto,
    truncate_notification_search, NotificationDto, NotificationInboxFilter, NotificationModel,
    NotificationReadFilter, MAX_NOTIFICATION_COUNT_CAP,
};

/// Typed failure from Valence-backed notification ops (before the Leptos boundary).
///
/// Client-facing strings are produced only by [`crate::ssr_support::map_ops_err`].
/// Variants do not embed Valence engine Display text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationOpsError {
    /// Valence query, get, mutable, or commit failed.
    Store,
    /// UTC midnight for "today" could not be constructed.
    InvalidMidnight,
}

impl std::fmt::Display for NotificationOpsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Store => write!(f, "notification store failed"),
            Self::InvalidMidnight => write!(f, "invalid local midnight"),
        }
    }
}

impl std::error::Error for NotificationOpsError {}

fn store_err(_err: valence::Error) -> NotificationOpsError {
    NotificationOpsError::Store
}

/// Treat privacy-hidden and missing rows as `None` so mark-read cannot enumerate peers.
///
/// # Errors
///
/// Returns [`NotificationOpsError::Store`] for Valence errors other than privacy /
/// not-found / pending-deletion (those become `Ok(None)`).
pub(crate) fn optional_notification(
    result: Result<Option<NotificationModel>, valence::Error>,
) -> Result<Option<NotificationModel>, NotificationOpsError> {
    match result {
        Ok(row) => Ok(row),
        Err(
            valence::Error::Privacy(_)
            | valence::Error::NotFound(_)
            | valence::Error::PendingDeletion(_),
        ) => Ok(None),
        Err(_) => Err(NotificationOpsError::Store),
    }
}

fn read_filter_label(filter: NotificationReadFilter) -> &'static str {
    match filter {
        NotificationReadFilter::All => "all",
        NotificationReadFilter::Unread => "unread",
        NotificationReadFilter::Read => "read",
    }
}

/// Fingerprint scope for one list: a cursor issued for another list, user,
/// read filter or search term decodes to `None`.
fn cursor_scope(list: &str, user_id: &RecordId, search: Option<&str>) -> String {
    serde_json::to_string(&(list, user_id.to_string(), search)).unwrap_or_default()
}

/// One page from [`read_page`].
struct PageRead {
    page: Page<NotificationDto>,
    /// `true` when the request's cursor decoded and the read resumed from it.
    by_cursor: bool,
    /// Raw backend rows read, before privacy filters (telemetry only).
    rows_read: usize,
}

/// Read one page of `query` newest first: from the request's cursor when it
/// decodes for `scope`, otherwise from `request.offset`.
///
/// Reads `limit + 1` rows to learn whether more follow. The next page must
/// start at that extra row. When every raw row read was returned or skipped,
/// the extra row sits at `start + skip + limit`. Otherwise rows Valence hid
/// lie in between: a read that skipped nothing (a cursor page or the first
/// page) reads `limit` rows again to learn exactly where the page ends, and a
/// deeper offset read returns no cursor.
async fn read_page(
    query: NotificationQuery<'_>,
    request: &PageRequest,
    scope: &str,
    limit: u32,
) -> Result<PageRead, NotificationOpsError> {
    let query = query
        .order_by_created_at(SortDirection::Desc)
        .order_by_id(SortDirection::Desc);
    let resume_from =
        PageCursor::from_request(request, scope).and_then(|c| u32::try_from(c.position).ok());
    let (start, skip, windowed) = match resume_from {
        Some(at) => {
            let mut q = query;
            q.inner = q.inner.resume_at(at);
            (at, 0, q)
        }
        None => {
            let offset = request.offset.min(MAX_QUERY_OFFSET);
            (0, offset, query.offset(offset))
        }
    };

    let (mut rows, stats) = windowed
        .clone()
        .limit(limit + 1)
        .fetch_with_stats()
        .await
        .map_err(store_err)?;
    let mut rows_read = stats.fetched;
    let page_len = limit as usize;

    let next_at = if rows.len() > page_len {
        if stats.fetched == skip as usize + page_len + 1 {
            start.checked_add(skip).and_then(|p| p.checked_add(limit))
        } else if skip > 0 {
            // A second offset read would re-read every row before the page
            // again; the client keeps paging by offset instead.
            None
        } else {
            let (_, exact) = windowed
                .limit(limit)
                .fetch_with_stats()
                .await
                .map_err(store_err)?;
            rows_read += exact.fetched;
            exact.resume
        }
    } else {
        // A short page that still resumes stopped at Valence's hidden-row budget.
        stats.resume
    };

    let has_more = rows.len() > page_len || next_at.is_some();
    rows.truncate(page_len);
    let next_cursor =
        next_at.map(|at| PageCursor::new(u64::from(at), request.query_fingerprint(scope)).encode());
    let page = Page {
        items: rows.iter().map(notification_to_dto).collect(),
        has_more,
        ..Page::default()
    }
    .with_next_cursor(next_cursor);

    Ok(PageRead {
        page,
        by_cursor: resume_from.is_some(),
        rows_read,
    })
}

fn path_label(by_cursor: bool) -> &'static str {
    if by_cursor {
        "cursor"
    } else {
        "offset"
    }
}

/// List up to 50 recent notifications for `user_id` (newest first).
///
/// # Errors
///
/// Returns [`NotificationOpsError::Store`] on Valence errors.
pub async fn list_for_user(
    valence: &Valence,
    user_id: RecordId,
) -> Result<Vec<NotificationDto>, NotificationOpsError> {
    async {
        let notifications: Vec<NotificationModel> = NotificationModel::query(valence, valence::use_!(r"In **notifications**, we **list Notification Model** so the product can show or process the matching set for this workflow. Callers allowed for **notifications** use the list; it is not a public dump of every field to anonymous visitors."))
            .where_user(RecordPredicate::Equals(user_id))
            .order_by_created_at(SortDirection::Desc)
            .limit(50)
            .await
            .map_err(store_err)?;

        let dtos: Vec<NotificationDto> = notifications.iter().map(notification_to_dto).collect();
        tracing::Span::current().record("result_len", dtos.len());
        Ok(dtos)
    }
    .instrument(tracing::info_span!(
        "uf_notifications.list",
        operation = "list",
        result_len = tracing::field::Empty,
    ))
    .await
}

/// Newest unread preview (max 10) for the bell dropdown.
///
/// # Errors
///
/// Returns [`NotificationOpsError::Store`] on Valence errors.
pub async fn unread_preview_for_user(
    valence: &Valence,
    user_id: RecordId,
) -> Result<Vec<NotificationDto>, NotificationOpsError> {
    async {
        let notifications: Vec<NotificationModel> = NotificationModel::query(valence, valence::use_!(r"In **notifications**, we **list Notification Model** so the product can show or process the matching set for this workflow. Callers allowed for **notifications** use the list; it is not a public dump of every field to anonymous visitors."))
            .where_user(RecordPredicate::Equals(user_id))
            .where_read_at_is_none()
            .order_by_created_at(SortDirection::Desc)
            .limit(10)
            .await
            .map_err(store_err)?;

        let dtos: Vec<NotificationDto> = notifications.iter().map(notification_to_dto).collect();
        tracing::Span::current().record("result_len", dtos.len());
        Ok(dtos)
    }
    .instrument(tracing::info_span!(
        "uf_notifications.unread_preview",
        operation = "unread_preview",
        result_len = tracing::field::Empty,
    ))
    .await
}

/// Paged unread rows for bell infinite scroll, by offset.
///
/// Same as [`unread_page_for_request`] with `PageRequest::new(offset, limit)`.
///
/// # Errors
///
/// Returns [`NotificationOpsError::Store`] on Valence errors.
pub async fn unread_page_for_user(
    valence: &Valence,
    user_id: RecordId,
    offset: u32,
    limit: u32,
) -> Result<Page<NotificationDto>, NotificationOpsError> {
    unread_page_for_request(valence, user_id, &PageRequest::new(offset, limit)).await
}

/// Paged unread rows for bell infinite scroll, newest first.
///
/// Resumes from `request.cursor` when it came from this user's unread list
/// with the same `limit`, so a deep page reads about one page of rows.
/// Otherwise (no cursor, or a stale, foreign or garbage one) it reads from
/// `request.offset`. Returns `next_cursor` on cursor pages and the first page
/// when more rows follow. The first offset page carries a capped
/// `total_count`; cursor pages carry none.
///
/// # Errors
///
/// Returns [`NotificationOpsError::Store`] on Valence errors.
pub async fn unread_page_for_request(
    valence: &Valence,
    user_id: RecordId,
    request: &PageRequest,
) -> Result<Page<NotificationDto>, NotificationOpsError> {
    let limit = clamp_notification_page_limit(request.limit);
    let offset = request.offset;
    let scope = cursor_scope("unread", &user_id, None);

    async {
        let query = NotificationModel::query(valence, valence::use_!(r"In **notifications**, we **list Notification Model** so the product can show or process the matching set for this workflow. Callers allowed for **notifications** use the list; it is not a public dump of every field to anonymous visitors."))
            .where_user(RecordPredicate::Equals(user_id.clone()))
            .where_read_at_is_none();
        let read = read_page(query, request, &scope, limit).await?;

        let total_count: Option<u64> = if !read.by_cursor && offset == 0 {
            let all_unread: Vec<NotificationModel> = NotificationModel::query(valence, valence::use_!(r"In **notifications**, we **list Notification Model** so the product can show or process the matching set for this workflow. Callers allowed for **notifications** use the list; it is not a public dump of every field to anonymous visitors."))
                .where_user(RecordPredicate::Equals(user_id))
                .where_read_at_is_none()
                .limit(MAX_NOTIFICATION_COUNT_CAP)
                .await
                .map_err(store_err)?;
            Some(cap_notification_count(all_unread.len()) as u64)
        } else {
            None
        };

        let span = tracing::Span::current();
        span.record("result_len", read.page.items.len());
        span.record("path", path_label(read.by_cursor));
        span.record("rows_read", read.rows_read);
        Ok(Page {
            total_count,
            ..read.page
        })
    }
    .instrument(tracing::info_span!(
        "uf_notifications.unread_page",
        operation = "unread_page",
        offset,
        limit,
        path = tracing::field::Empty,
        rows_read = tracing::field::Empty,
        result_len = tracing::field::Empty,
    ))
    .await
}

/// Unread count (capped).
///
/// # Errors
///
/// Returns [`NotificationOpsError::Store`] on Valence errors.
pub async fn unread_count_for_user(
    valence: &Valence,
    user_id: RecordId,
) -> Result<usize, NotificationOpsError> {
    async {
        let notifications: Vec<NotificationModel> = NotificationModel::query(valence, valence::use_!(r"In **notifications**, we **list Notification Model** so the product can show or process the matching set for this workflow. Callers allowed for **notifications** use the list; it is not a public dump of every field to anonymous visitors."))
            .where_user(RecordPredicate::Equals(user_id))
            .where_read_at_is_none()
            .limit(MAX_NOTIFICATION_COUNT_CAP)
            .await
            .map_err(store_err)?;

        let count = cap_notification_count(notifications.len());
        tracing::Span::current().record("result_len", count);
        Ok(count)
    }
    .instrument(tracing::info_span!(
        "uf_notifications.unread_count",
        operation = "unread_count",
        result_len = tracing::field::Empty,
    ))
    .await
}

/// Count of notifications created at or after local UTC midnight today.
///
/// # Errors
///
/// Returns [`NotificationOpsError::InvalidMidnight`] when midnight cannot be
/// constructed, or [`NotificationOpsError::Store`] on Valence errors.
pub async fn today_count_for_user(
    valence: &Valence,
    user_id: RecordId,
) -> Result<usize, NotificationOpsError> {
    async {
        let Some(midnight) = Utc::now().date_naive().and_hms_opt(0, 0, 0) else {
            return Err(NotificationOpsError::InvalidMidnight);
        };
        let today_start = DateTime::<Utc>::from_naive_utc_and_offset(midnight, Utc);

        let notifications: Vec<NotificationModel> = NotificationModel::query(valence, valence::use_!(r"In **notifications**, we **list Notification Model** so the product can show or process the matching set for this workflow. Callers allowed for **notifications** use the list; it is not a public dump of every field to anonymous visitors."))
            .where_user(RecordPredicate::Equals(user_id))
            .where_created_at(DateTimePredicate::After(today_start))
            .limit(MAX_NOTIFICATION_COUNT_CAP)
            .await
            .map_err(store_err)?;

        let count = cap_notification_count(notifications.len());
        tracing::Span::current().record("result_len", count);
        Ok(count)
    }
    .instrument(tracing::info_span!(
        "uf_notifications.today_count",
        operation = "today_count",
        result_len = tracing::field::Empty,
    ))
    .await
}

/// Total notification count for the user (capped).
///
/// # Errors
///
/// Returns [`NotificationOpsError::Store`] on Valence errors.
pub async fn notification_count_for_user(
    valence: &Valence,
    user_id: RecordId,
) -> Result<usize, NotificationOpsError> {
    async {
        let notifications: Vec<NotificationModel> = NotificationModel::query(valence, valence::use_!(r"In **notifications**, we **list Notification Model** so the product can show or process the matching set for this workflow. Callers allowed for **notifications** use the list; it is not a public dump of every field to anonymous visitors."))
            .where_user(RecordPredicate::Equals(user_id))
            .limit(MAX_NOTIFICATION_COUNT_CAP)
            .await
            .map_err(store_err)?;

        let count = cap_notification_count(notifications.len());
        tracing::Span::current().record("result_len", count);
        Ok(count)
    }
    .instrument(tracing::info_span!(
        "uf_notifications.notification_count",
        operation = "notification_count",
        result_len = tracing::field::Empty,
    ))
    .await
}

/// Inbox page with search + read filter, by offset.
///
/// Same as [`notifications_page_for_request`] with `PageRequest::new(offset, limit)`.
///
/// # Errors
///
/// Returns [`NotificationOpsError::Store`] on Valence errors.
pub async fn notifications_page_for_user(
    valence: &Valence,
    user_id: RecordId,
    offset: u32,
    limit: u32,
    query: Option<String>,
    read_filter: NotificationReadFilter,
) -> Result<Page<NotificationDto>, NotificationOpsError> {
    notifications_page_for_request(
        valence,
        user_id,
        &PageRequest::new(offset, limit),
        query,
        read_filter,
    )
    .await
}

/// Inbox page with search + read filter, newest first.
///
/// Resumes from `request.cursor` when it came from this user's inbox with the
/// same read filter, search and `limit`, so a deep page reads about one page
/// of rows. Otherwise (no cursor, or a stale, foreign or garbage one) it reads
/// from `request.offset`. Returns `next_cursor` on cursor pages and the first
/// page when more rows follow. The first offset page carries a capped
/// `total_count`; cursor pages carry none.
///
/// # Errors
///
/// Returns [`NotificationOpsError::Store`] on Valence errors.
pub async fn notifications_page_for_request(
    valence: &Valence,
    user_id: RecordId,
    request: &PageRequest,
    query: Option<String>,
    read_filter: NotificationReadFilter,
) -> Result<Page<NotificationDto>, NotificationOpsError> {
    inbox_page_for_request(
        valence,
        user_id,
        request,
        query,
        read_filter,
        &NotificationInboxFilter::default(),
    )
    .await
}

/// Registered kind ids `filter` admits, or `None` when it admits every kind.
fn inbox_kind_ids(filter: &NotificationInboxFilter) -> Option<Vec<&'static str>> {
    filter.is_active().then(|| {
        uf_notifications_core::kinds()
            .into_iter()
            .filter(|k| !filter.asks_action || k.asks_action)
            .filter(|k| filter.app_id.as_deref().is_none_or(|app| k.app == app))
            .map(|k| k.id)
            .collect()
    })
}

/// [`notifications_page_for_request`] narrowed by an inbox filter.
///
/// `filter.asks_action` keeps kinds that ask the reader to act and
/// `filter.app_id` keeps one app's kinds, both from the kind registry, so
/// unregistered kinds never match an active filter. A filter no registered
/// kind matches returns an empty page. Cursors carry the filter, so one issued
/// under another filter falls back to `offset`.
///
/// # Errors
///
/// Returns [`NotificationOpsError::Store`] on Valence errors.
pub async fn inbox_page_for_request(
    valence: &Valence,
    user_id: RecordId,
    request: &PageRequest,
    query: Option<String>,
    read_filter: NotificationReadFilter,
    inbox_filter: &NotificationInboxFilter,
) -> Result<Page<NotificationDto>, NotificationOpsError> {
    let limit = clamp_notification_page_limit(request.limit);
    let offset = request.offset;
    let filter = read_filter_label(read_filter);
    let search_term = query
        .as_deref()
        .map(truncate_notification_search)
        .filter(|s| !s.is_empty());
    let has_query = search_term.is_some();
    let list = if inbox_filter.is_active() {
        serde_json::to_string(&(filter, inbox_filter)).unwrap_or_default()
    } else {
        filter.to_string()
    };
    let scope = cursor_scope(&list, &user_id, search_term.as_deref());
    let kind_ids = inbox_kind_ids(inbox_filter);

    // Boxed: the filter and union branches make this future large for callers.
    Box::pin(async {
        let base = {
            let mut q = NotificationModel::query(valence, valence::use_!(r"In **notifications**, we **list Notification Model** so the product can show or process the matching set for this workflow. Callers allowed for **notifications** use the list; it is not a public dump of every field to anonymous visitors."))
                .where_user(RecordPredicate::Equals(user_id.clone()));
            match read_filter {
                NotificationReadFilter::Unread => q = q.where_read_at_is_none(),
                NotificationReadFilter::Read => q = q.where_read_at_is_some(),
                NotificationReadFilter::All => {}
            }
            q
        };

        let by_kind: Vec<NotificationQuery<'_>> = match &kind_ids {
            None => vec![base],
            Some(ids) => ids
                .iter()
                .map(|id| {
                    base.clone()
                        .where_kind(StringPredicate::Equals((*id).to_string()))
                })
                .collect(),
        };
        let branches: Vec<NotificationQuery<'_>> = match search_term {
            Some(ref term) => by_kind
                .into_iter()
                .flat_map(|q| {
                    [
                        q.clone()
                            .where_title(StringPredicate::Contains(term.clone())),
                        q.where_message(StringPredicate::Contains(term.clone())),
                    ]
                })
                .collect(),
            None => by_kind,
        };
        let Some(filtered) = branches.into_iter().reduce(NotificationQuery::union) else {
            // An active filter that no registered kind matches.
            tracing::Span::current().record("result_len", 0);
            return Ok(Page {
                total_count: (offset == 0).then_some(0),
                ..Page::default()
            });
        };

        let read = read_page(filtered.clone(), request, &scope, limit).await?;

        let total_count: Option<u64> = if !read.by_cursor && offset == 0 {
            let all: Vec<NotificationModel> = filtered
                .limit(MAX_NOTIFICATION_COUNT_CAP)
                .await
                .map_err(store_err)?;
            Some(cap_notification_count(all.len()) as u64)
        } else {
            None
        };

        let span = tracing::Span::current();
        span.record("result_len", read.page.items.len());
        span.record("path", path_label(read.by_cursor));
        span.record("rows_read", read.rows_read);
        Ok(Page {
            total_count,
            ..read.page
        })
    }
    .instrument(tracing::info_span!(
        "uf_notifications.page",
        operation = "page",
        offset,
        limit,
        filter,
        has_query,
        inbox_filter = inbox_filter.is_active(),
        path = tracing::field::Empty,
        rows_read = tracing::field::Empty,
        result_len = tracing::field::Empty,
    )))
    .await
}

/// Mark all unread notifications read; returns committed count.
///
/// Loads at most [`MAX_NOTIFICATION_COUNT_CAP`] unread rows. Individual row
/// persist failures are skipped and logged at `warn` with `error_class` (no
/// Valence Display / PII); the returned count may be smaller than the query.
///
/// # Errors
///
/// Returns [`NotificationOpsError::Store`] when the unread query fails.
pub async fn mark_all_read_for_user(
    valence: &Valence,
    user_id: RecordId,
) -> Result<u32, NotificationOpsError> {
    async {
        let unread: Vec<NotificationModel> = NotificationModel::query(valence, valence::use_!(r"In **notifications**, we **list Notification Model** so the product can show or process the matching set for this workflow. Callers allowed for **notifications** use the list; it is not a public dump of every field to anonymous visitors."))
            .where_user(RecordPredicate::Equals(user_id))
            .where_read_at_is_none()
            .limit(MAX_NOTIFICATION_COUNT_CAP)
            .await
            .map_err(store_err)?;

        let now = Utc::now();
        let mut committed: u32 = 0;
        let mut rows_skipped: u32 = 0;

        for notification in unread {
            let id_str = notification
                .id()
                .map(|t| {
                    let s = t.to_string();
                    s.split(':')
                        .next_back()
                        .unwrap_or(&s)
                        .trim_matches(|c| c == '⟨' || c == '⟩')
                        .to_string()
                })
                .unwrap_or_default();

            if id_str.is_empty() {
                rows_skipped = rows_skipped.saturating_add(1);
                tracing::warn!(
                    operation = "mark_all",
                    outcome = "row_skip",
                    error_class = "missing_id"
                );
                continue;
            }
            match notification.get_mutable(valence, valence::use_!(r"In **notifications**, we **update this data** so later steps see the latest values for this workflow. Callers allowed for **notifications** use the updated data; this is not a public export of unrelated fields.")).set_read_at(now) {
                Ok(mutable) => match mutable.commit().await {
                    Ok(_) => {
                        committed = committed.saturating_add(1);
                    }
                    Err(_) => {
                        rows_skipped = rows_skipped.saturating_add(1);
                        tracing::warn!(
                            operation = "mark_all",
                            outcome = "row_skip",
                            error_class = "commit"
                        );
                    }
                },
                Err(_) => {
                    rows_skipped = rows_skipped.saturating_add(1);
                    tracing::warn!(
                        operation = "mark_all",
                        outcome = "row_skip",
                        error_class = "set_read_at"
                    );
                }
            }
        }

        tracing::Span::current().record("result_len", committed);
        tracing::Span::current().record("rows_skipped", rows_skipped);
        tracing::Span::current()
            .record("outcome", if rows_skipped == 0 { "ok" } else { "partial" });
        Ok(committed)
    }
    .instrument(tracing::info_span!(
        "uf_notifications.mark_all",
        operation = "mark_all",
        outcome = tracing::field::Empty,
        result_len = tracing::field::Empty,
        rows_skipped = tracing::field::Empty,
    ))
    .await
}

/// Mark one notification read. Missing/hidden rows → `Ok(())`.
///
/// # Errors
///
/// Returns [`NotificationOpsError::Store`] on store errors other than
/// privacy/not-found.
pub async fn mark_read_for_user(
    valence: &Valence,
    notification_id: Uuid,
) -> Result<(), NotificationOpsError> {
    async {
        let id_str = notification_id.to_string();
        let maybe_notification: Option<NotificationModel> =
            optional_notification(NotificationModel::get(&id_str, valence, valence::use_!(r"In **notifications**, we **load Notification Model** so the application can decide what to do next in this workflow. The result is used by **notifications** logic—not necessarily displayed on a page unless that feature’s UI shows it.")).await)?;

        if let Some(notification) = maybe_notification {
            notification
                .get_mutable(valence, valence::use_!(r"In **notifications**, we **update this data** so later steps see the latest values for this workflow. Callers allowed for **notifications** use the updated data; this is not a public export of unrelated fields."))
                .set_read_at(Utc::now())
                .map_err(store_err)?
                .commit()
                .await
                .map_err(store_err)?;
            tracing::Span::current().record("outcome", "updated");
        } else {
            tracing::Span::current().record("outcome", "not_found");
        }
        Ok(())
    }
    .instrument(tracing::info_span!(
        "uf_notifications.mark_read",
        operation = "mark_read",
        outcome = tracing::field::Empty,
    ))
    .await
}

/// Mark one notification unread. Missing/hidden rows → `Ok(())`.
///
/// # Errors
///
/// Same store semantics as [`mark_read_for_user`].
pub async fn mark_unread_for_user(
    valence: &Valence,
    notification_id: Uuid,
) -> Result<(), NotificationOpsError> {
    async {
        let id_str = notification_id.to_string();
        let maybe_notification: Option<NotificationModel> =
            optional_notification(NotificationModel::get(&id_str, valence, valence::use_!(r"In **notifications**, we **load Notification Model** so the application can decide what to do next in this workflow. The result is used by **notifications** logic—not necessarily displayed on a page unless that feature’s UI shows it.")).await)?;

        if let Some(notification) = maybe_notification {
            notification
                .get_mutable(valence, valence::use_!(r"In **notifications**, we **update this data** so later steps see the latest values for this workflow. Callers allowed for **notifications** use the updated data; this is not a public export of unrelated fields."))
                .clear_read_at()
                .commit()
                .await
                .map_err(store_err)?;
            tracing::Span::current().record("outcome", "updated");
        } else {
            tracing::Span::current().record("outcome", "not_found");
        }
        Ok(())
    }
    .instrument(tracing::info_span!(
        "uf_notifications.mark_unread",
        operation = "mark_unread",
        outcome = tracing::field::Empty,
    ))
    .await
}

/// Delete one of the caller's notifications. Missing/hidden rows → `Ok(())`,
/// so a caller can't tell another person's id from an unknown one.
///
/// The row is queued for Valence deletion: it stops showing in reads at once
/// and the deletion run removes it afterwards. Runs as whatever actor
/// `valence` carries; the schema's delete policy allows the owner and System.
///
/// # Errors
///
/// [`NotificationOpsError::Store`] when the load or the delete fails, including
/// a delete policy denial on a row the caller can read.
pub async fn delete_for_user(
    valence: &Valence,
    notification_id: Uuid,
) -> Result<(), NotificationOpsError> {
    async {
        let id_str = notification_id.to_string();
        let maybe_notification: Option<NotificationModel> =
            optional_notification(NotificationModel::get(&id_str, valence, valence::use_!(r"In **notifications**, we **look up the notification you asked to delete** to confirm it's yours before removing it. Nothing from it is shown; it only decides whether the delete goes ahead.")).await)?;

        if maybe_notification.is_some() {
            NotificationModel::delete(&id_str, valence, valence::use_!(r"In **notifications**, we **delete a notification** the signed-in person removed from their inbox. Only the owner (or a System job) may delete it."))
                .await
                .map_err(store_err)?;
            tracing::Span::current().record("outcome", "deleted");
        } else {
            tracing::Span::current().record("outcome", "not_found");
        }
        Ok(())
    }
    .instrument(tracing::info_span!(
        "uf_notifications.delete",
        operation = "delete",
        outcome = tracing::field::Empty,
    ))
    .await
}
