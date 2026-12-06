//! Canonical web client hash-route constructors shared across Hub crates.
//!
//! Keep each unified route here rather than duplicating `format!("#/...")` literals downstream.

/// Hash-route prefix for the web mail-thread detail page (`#/mail/t/:id`).
///
/// Matches:
/// - `web/src/App.tsx:419` (`a === "mail" || a.startsWith("mail?") ? (b === "t" && c ? <ThreadView key={c} id={c} /> : <MailView />)`)
/// - `web/src/mail/thread.tsx:1` (`#/mail/t/:id`)
/// - `web/src/mail/list.tsx:74` (`go("#/mail/t/" + t.id)`)
pub const MAIL_THREAD_HREF_PREFIX: &str = "#/mail/t/";

/// Builds the canonical web hash route for a mail-thread detail page (`#/mail/t/:id`).
///
/// Callers must filter empty thread IDs before calling when an absent ID represents no link.
pub fn mail_thread_href(thread_id: &str) -> String {
    format!("{MAIL_THREAD_HREF_PREFIX}{thread_id}")
}
