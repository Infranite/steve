//! Workspace notifications: things that happened (a release went out, items were archived,
//! a system/security alert fired) rather than conversation.
//!
//! Backed by typed `thread_notices` rows ([`crate::thread::post_notice_with_causal_key`] /
//! [`crate::thread::list_notices`]). A failure without an item ([`NoticeClass::ItemlessFail`])
//! also leaves one line in the main conversation ([`MAIN_SPACE`]) pointing back at the notice via
//! `meta.notice.ref`. An item's failure is already represented by its own failure card, so it does
//! not post a second line in the main conversation.
//!
//! By type construction in [`NoticeClass`], item-less failures cannot be posted without a
//! validated [`NoticeCausalKey`]; the storage boundary ([`crate::thread::post_notice_with_causal_key`])
//! enforces the same invariant with [`NoticeContractError`].

use serde::Serialize;

#[cfg(test)]
use crate::StoreError;
use crate::{Result, Store, W};

/// Message space for the workspace's main conversation.
pub const MAIN_SPACE: &str = "steve";

/// Contract violation when constructing or writing a `thread_notices` row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum NoticeContractError {
    #[error("notice causal_key must not be empty or whitespace-only")]
    EmptyCausalKey,
    #[error("item-less fail notice must carry a non-empty causal_key")]
    ItemlessFailMissingCausalKey,
}

/// Validated non-empty causal key associating a workspace notice with its underlying condition or
/// deduplicated event stream.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct NoticeCausalKey(String);

impl NoticeCausalKey {
    /// Validate and trim a causal key; rejects empty or whitespace-only keys.
    #[cfg(test)]
    pub(crate) fn try_new(raw: impl Into<String>) -> Result<Self> {
        let trimmed = raw.into().trim().to_owned();
        if trimmed.is_empty() {
            return Err(StoreError::InvalidNotice(
                NoticeContractError::EmptyCausalKey,
            ));
        }
        Ok(Self(trimmed))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn escape_key_part(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '%' => out.push_str("%25"),
            ':' => out.push_str("%3A"),
            _ => out.push(ch),
        }
    }
    out
}

fn normalize_key_part(raw: &str) -> &str {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        "unknown"
    } else {
        trimmed
    }
}

/// Classification of an external channel trigger guard decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerGuardVerdict {
    Probe,
    Unsure,
}

impl TriggerGuardVerdict {
    /// Structured notice i18n code emitted for this verdict.
    pub const fn code(self) -> &'static str {
        match self {
            Self::Probe => "hub.notice.trigger_guard_probe",
            Self::Unsure => "hub.notice.trigger_guard_unsure",
        }
    }
}

/// Typed identity for item-less notices whose causal key is derived by a single constructor
/// ([`NoticeCause::causal_key`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeCause<'a> {
    /// Outbox delivery stopped retrying dead events for `consumer_id` in the target workspace.
    OutboxDead { consumer_id: &'a str },
    /// Repeated connection takeover paused Node `node_id` in the global directory workspace.
    NodeTakeoverSuspected { node_id: &'a str },
    /// Trigger-word reply could not be sent via channel connection `connection_id`.
    TriggerUnsendable { connection_id: &'a str },
    /// Channel trigger guard declined (`Probe`) a sender in a space.
    TriggerGuardProbe {
        space_id: &'a str,
        sender_id: &'a str,
    },
    /// Harness upgrade on `node_id` for `harness_id` (shared across auto/manual triggers).
    HarnessUpgrade {
        node_id: &'a str,
        harness_id: &'a str,
    },
    /// Workspace GitHub analysis blocked because no usable harness is currently available.
    GithubAnalysisHarnessBlocked,
    /// Rollback report in `releases/rollback.json` not bound to any tracked item.
    UnlinkedRollback { version: &'a str },
    /// Release report in `releases/result.json` not bound to any tracked item.
    UnlinkedRelease { version: &'a str },
    /// Plaintext credential exposure alert detected in a digest batch child item.
    DigestSecurityExposure { child_item_id: &'a str },
}

impl NoticeCause<'_> {
    /// Single source of truth constructing the deterministic `thread_notices.causal_key`.
    pub fn causal_key(&self) -> NoticeCausalKey {
        let raw = match *self {
            Self::OutboxDead { consumer_id } => format!(
                "hub.notice.outbox_dead:{}",
                escape_key_part(normalize_key_part(consumer_id))
            ),
            Self::NodeTakeoverSuspected { node_id } => format!(
                "hub.node.takeover_suspected:{}",
                escape_key_part(normalize_key_part(node_id))
            ),
            Self::TriggerUnsendable { connection_id } => format!(
                "hub.notice.trigger_unsendable:{}",
                escape_key_part(normalize_key_part(connection_id))
            ),
            Self::TriggerGuardProbe {
                space_id,
                sender_id,
            } => format!(
                "{}:{}:{}",
                TriggerGuardVerdict::Probe.code(),
                escape_key_part(normalize_key_part(space_id)),
                escape_key_part(normalize_key_part(sender_id))
            ),
            Self::HarnessUpgrade {
                node_id,
                harness_id,
            } => format!(
                "hub.node.harness_upgrade:{}:{}",
                escape_key_part(normalize_key_part(node_id)),
                escape_key_part(normalize_key_part(harness_id))
            ),
            Self::GithubAnalysisHarnessBlocked => "github.analysis.harness_blocked".to_owned(),
            Self::UnlinkedRollback { version } => format!(
                "release.rollback_unlinked:{}",
                escape_key_part(normalize_key_part(version))
            ),
            Self::UnlinkedRelease { version } => format!(
                "release.result_unlinked:{}",
                escape_key_part(normalize_key_part(version))
            ),
            Self::DigestSecurityExposure { child_item_id } => format!(
                "digest.security:{}",
                escape_key_part(normalize_key_part(child_item_id))
            ),
        };
        NoticeCausalKey(raw)
    }
}

/// Non-failing notification severity levels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NonFailLevel {
    Info,
    Success,
    Warn,
}

impl NonFailLevel {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Success => "success",
            Self::Warn => "warn",
        }
    }
}

/// Typed classification enforcing that an item-less `fail` notice always carries a
/// [`NoticeCausalKey`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoticeClass<'a> {
    NonFail {
        level: NonFailLevel,
        item_id: Option<&'a str>,
        causal_key: Option<NoticeCausalKey>,
    },
    ItemFail {
        item_id: &'a str,
        causal_key: Option<NoticeCausalKey>,
    },
    ItemlessFail {
        causal_key: NoticeCausalKey,
    },
}

impl<'a> NoticeClass<'a> {
    pub fn info(item_id: Option<&'a str>) -> Self {
        Self::NonFail {
            level: NonFailLevel::Info,
            item_id,
            causal_key: None,
        }
    }

    pub fn success(item_id: Option<&'a str>) -> Self {
        Self::NonFail {
            level: NonFailLevel::Success,
            item_id,
            causal_key: None,
        }
    }

    pub fn warn(item_id: Option<&'a str>) -> Self {
        Self::NonFail {
            level: NonFailLevel::Warn,
            item_id,
            causal_key: None,
        }
    }

    pub fn item_fail(item_id: &'a str) -> Self {
        Self::ItemFail {
            item_id,
            causal_key: None,
        }
    }

    pub fn itemless_fail(cause: NoticeCause<'_>) -> Self {
        Self::ItemlessFail {
            causal_key: cause.causal_key(),
        }
    }

    /// Attach a typed [`NoticeCause`]'s causal key to any notice class.
    pub fn with_cause(self, cause: NoticeCause<'_>) -> Self {
        self.with_causal_key(cause.causal_key())
    }

    /// Attach an explicit validated [`NoticeCausalKey`] to any notice class.
    pub(crate) fn with_causal_key(self, key: NoticeCausalKey) -> Self {
        match self {
            Self::NonFail { level, item_id, .. } => Self::NonFail {
                level,
                item_id,
                causal_key: Some(key),
            },
            Self::ItemFail { item_id, .. } => Self::ItemFail {
                item_id,
                causal_key: Some(key),
            },
            Self::ItemlessFail { .. } => Self::ItemlessFail { causal_key: key },
        }
    }

    pub fn decompose(&self) -> (&'static str, Option<&'a str>, Option<&str>, bool) {
        match self {
            Self::NonFail {
                level,
                item_id,
                causal_key,
            } => (
                level.as_str(),
                *item_id,
                causal_key.as_ref().map(NoticeCausalKey::as_str),
                false,
            ),
            Self::ItemFail {
                item_id,
                causal_key,
            } => (
                "fail",
                Some(*item_id),
                causal_key.as_ref().map(NoticeCausalKey::as_str),
                false,
            ),
            Self::ItemlessFail { causal_key } => ("fail", None, Some(causal_key.as_str()), true),
        }
    }
}

pub(crate) fn metric_code(code: Option<&str>) -> String {
    match code.map(str::trim).filter(|s| !s.is_empty()) {
        Some(c) => c.to_owned(),
        None => "uncoded".to_owned(),
    }
}

/// One workspace notification (`GET /api/notifications` entry shape, minus hub-side `closed`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Notice {
    pub id: String,
    /// release | archive | system | disk | memory | channel | security
    pub kind: String,
    /// info | success | warn | fail
    pub level: String,
    pub text: String,
    pub code: Option<String>,
    pub params: Option<serde_json::Value>,
    pub item_id: Option<String>,
    pub created: i64,
}

/// Record a workspace notification in its own transaction. Returns the notification's id.
pub fn post(
    store: &Store,
    ws: &str,
    kind: &str,
    class: NoticeClass<'_>,
    text: &str,
) -> Result<String> {
    store.write(|tx| post_in(tx, ws, kind, class, text))
}

/// Record a structured workspace notification in its own transaction. Returns the notification's id.
pub fn post_coded(
    store: &Store,
    ws: &str,
    kind: &str,
    class: NoticeClass<'_>,
    text: &str,
    code: &str,
    params: &serde_json::Value,
) -> Result<String> {
    store.write(|tx| post_coded_in(tx, ws, kind, class, text, code, params))
}

/// Record a workspace notification inside the caller's transaction: what happened and its
/// notification commit or roll back together.
pub fn post_in(
    tx: &mut W<'_>,
    ws: &str,
    kind: &str,
    class: NoticeClass<'_>,
    text: &str,
) -> Result<String> {
    let (level, item, causal_key, post_host_line) = class.decompose();
    let row = crate::thread::post_notice_with_causal_key(
        tx,
        ws,
        kind,
        level,
        text,
        None,
        None,
        item,
        causal_key,
        post_host_line,
        crate::now(),
    )?;
    Ok(row.id)
}

/// Record a structured workspace notification inside the caller's transaction.
#[allow(clippy::too_many_arguments)]
pub fn post_coded_in(
    tx: &mut W<'_>,
    ws: &str,
    kind: &str,
    class: NoticeClass<'_>,
    text: &str,
    code: &str,
    params: &serde_json::Value,
) -> Result<String> {
    let (level, item, causal_key, post_host_line) = class.decompose();
    let row = crate::thread::post_notice_with_causal_key(
        tx,
        ws,
        kind,
        level,
        text,
        Some(code),
        Some(params),
        item,
        causal_key,
        post_host_line,
        crate::now(),
    )?;
    Ok(row.id)
}

/// Typed reason why open notices matching a [`NoticeCause`] were closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeCloseReason {
    /// The underlying condition recovered (or its subject was revoked/unregistered).
    Recovered,
    /// Explicitly dismissed without claiming recovery.
    Dismissed,
    /// Consecutive default-branch CI failure streak reset after a non-infra outcome.
    Reset,
    /// Repository automation was disabled.
    RepoDisabled,
    /// Repository was unlinked from the workspace.
    RepoUnlinked,
    /// Operator settled the associated alert decision without dismissing.
    Resolved,
}

impl NoticeCloseReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Recovered => "recovered",
            Self::Dismissed => "dismissed",
            Self::Reset => "reset",
            Self::RepoDisabled => "repo_disabled",
            Self::RepoUnlinked => "repo_unlinked",
            Self::Resolved => "resolved",
        }
    }

    pub const fn metric_outcome(self) -> Option<&'static str> {
        match self {
            Self::Recovered => Some("closed_recovered"),
            Self::Dismissed
            | Self::Reset
            | Self::RepoDisabled
            | Self::RepoUnlinked
            | Self::Resolved => None,
        }
    }
}

/// Close open notices matching `cause`'s canonical causal key inside an existing transaction.
pub fn close_cause_in(
    tx: &mut W<'_>,
    ws: &str,
    cause: NoticeCause<'_>,
    reason: NoticeCloseReason,
    at: i64,
) -> Result<u64> {
    crate::thread::close_open_notices_by_causal_key(tx, ws, cause.causal_key().as_str(), reason, at)
}

/// Close open notices matching `cause`'s canonical causal key in its own transaction.
pub fn close_cause(
    store: &Store,
    ws: &str,
    cause: NoticeCause<'_>,
    reason: NoticeCloseReason,
) -> Result<u64> {
    store.write(|tx| close_cause_in(tx, ws, cause, reason, crate::now()))
}

/// Recent workspace notifications, newest first (ties: later insert first), at most `limit`.
pub fn list_recent(store: &Store, ws: &str, limit: i64) -> Result<Vec<Notice>> {
    let rows = store.read(|r| crate::thread::list_notices(r, ws, limit.max(0)))?;
    Ok(rows
        .into_iter()
        .map(|n| Notice {
            id: n.id,
            kind: n.kind,
            level: n.level,
            text: n.text,
            code: n.code,
            params: n.params,
            item_id: n.item_id,
            created: n.created,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{NoPublisher, WS};
    use serde_json::json;

    #[test]
    fn only_itemless_failures_mirror_into_main_conversation() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("steve.db"), NoPublisher).unwrap();
        store.ensure_workspace().unwrap();

        let info_id = post(&store, WS, "memory", NoticeClass::info(None), "remembered").unwrap();
        let item_fail_id = post(
            &store,
            WS,
            "release",
            NoticeClass::item_fail("ST-1"),
            "release failed",
        )
        .unwrap();
        let sys_fail_id = post(
            &store,
            WS,
            "system",
            NoticeClass::itemless_fail(NoticeCause::OutboxDead {
                consumer_id: "test_system_down",
            }),
            "system down",
        )
        .unwrap();

        let notices = list_recent(&store, WS, 10).unwrap();
        assert_eq!(notices.len(), 3);
        let ids: Vec<&str> = notices.iter().map(|n| n.id.as_str()).collect();
        assert!(ids.contains(&info_id.as_str()));
        assert!(ids.contains(&item_fail_id.as_str()));
        assert!(ids.contains(&sys_fail_id.as_str()));

        let main = store.messages().list(WS, MAIN_SPACE, 10).unwrap();
        assert_eq!(main.len(), 1);
        assert_eq!(main[0].text, "system down");
        assert_eq!(main[0].meta["notice"]["ref"], json!(sys_fail_id));
    }

    #[test]
    fn storage_boundary_rejects_itemless_fail_without_non_empty_causal_key() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("steve.db"), NoPublisher).unwrap();
        store.ensure_workspace().unwrap();

        assert!(matches!(
            NoticeCausalKey::try_new("   "),
            Err(StoreError::InvalidNotice(
                NoticeContractError::EmptyCausalKey
            ))
        ));

        let err_missing = store
            .write(|w| {
                crate::thread::post_notice_with_causal_key(
                    w, WS, "system", "fail", "no key", None, None, None, None, true, 100,
                )
            })
            .unwrap_err();
        assert!(matches!(
            err_missing,
            StoreError::InvalidNotice(NoticeContractError::ItemlessFailMissingCausalKey)
        ));

        let err_blank_item = store
            .write(|w| {
                crate::thread::post_notice_with_causal_key(
                    w,
                    WS,
                    "system",
                    "fail",
                    "blank item",
                    None,
                    None,
                    Some("   "),
                    None,
                    true,
                    100,
                )
            })
            .unwrap_err();
        assert!(matches!(
            err_blank_item,
            StoreError::InvalidNotice(NoticeContractError::ItemlessFailMissingCausalKey)
        ));

        let err_blank_release = store
            .write(|w| {
                crate::thread::post_notice_with_causal_key(
                    w,
                    WS,
                    "release",
                    "fail",
                    "blank release item",
                    None,
                    None,
                    Some("   "),
                    None,
                    true,
                    100,
                )
            })
            .unwrap_err();
        assert!(matches!(
            err_blank_release,
            StoreError::InvalidNotice(NoticeContractError::ItemlessFailMissingCausalKey)
        ));

        let err_blank_key = store
            .write(|w| {
                crate::thread::post_notice_with_causal_key(
                    w,
                    WS,
                    "system",
                    "fail",
                    "blank key",
                    None,
                    None,
                    None,
                    Some("   "),
                    true,
                    100,
                )
            })
            .unwrap_err();
        assert!(matches!(
            err_blank_key,
            StoreError::InvalidNotice(NoticeContractError::EmptyCausalKey)
        ));

        let a = NoticeCause::HarnessUpgrade {
            node_id: "a:b",
            harness_id: "c",
        }
        .causal_key();
        let b = NoticeCause::HarnessUpgrade {
            node_id: "a",
            harness_id: "b:c",
        }
        .causal_key();
        assert_ne!(a, b);
    }

    #[test]
    fn thread_notice_metrics_track_posted_and_recovered_by_code() {
        use std::collections::BTreeMap;
        use std::sync::{Arc, Mutex};

        type CounterKey = (String, BTreeMap<String, String>);
        #[derive(Default)]
        struct StoreRecorder(Mutex<BTreeMap<CounterKey, u64>>);
        struct LocalRecorder(Arc<StoreRecorder>);
        struct CounterHandle(CounterKey, Arc<StoreRecorder>);
        impl metrics::CounterFn for CounterHandle {
            fn increment(&self, value: u64) {
                *self.1.0.lock().unwrap().entry(self.0.clone()).or_default() += value;
            }
            fn absolute(&self, value: u64) {
                self.1.0.lock().unwrap().insert(self.0.clone(), value);
            }
        }
        impl metrics::Recorder for LocalRecorder {
            fn describe_counter(
                &self,
                _key: metrics::KeyName,
                _unit: Option<metrics::Unit>,
                _description: metrics::SharedString,
            ) {
            }
            fn describe_gauge(
                &self,
                _key: metrics::KeyName,
                _unit: Option<metrics::Unit>,
                _description: metrics::SharedString,
            ) {
            }
            fn describe_histogram(
                &self,
                _key: metrics::KeyName,
                _unit: Option<metrics::Unit>,
                _description: metrics::SharedString,
            ) {
            }
            fn register_counter(
                &self,
                key: &metrics::Key,
                _metadata: &metrics::Metadata<'_>,
            ) -> metrics::Counter {
                let labels = key
                    .labels()
                    .map(|l| (l.key().to_owned(), l.value().to_owned()))
                    .collect();
                metrics::Counter::from_arc(Arc::new(CounterHandle(
                    (key.name().to_owned(), labels),
                    self.0.clone(),
                )))
            }
            fn register_gauge(
                &self,
                _key: &metrics::Key,
                _metadata: &metrics::Metadata<'_>,
            ) -> metrics::Gauge {
                metrics::Gauge::noop()
            }
            fn register_histogram(
                &self,
                _key: &metrics::Key,
                _metadata: &metrics::Metadata<'_>,
            ) -> metrics::Histogram {
                metrics::Histogram::noop()
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("steve.db"), NoPublisher).unwrap();
        store.ensure_workspace().unwrap();
        let rec = Arc::new(StoreRecorder::default());
        let local = LocalRecorder(rec.clone());

        metrics::with_local_recorder(&local, || {
            let cause = NoticeCause::TriggerUnsendable {
                connection_id: "con_1",
            };
            post_coded(
                &store,
                WS,
                "channel",
                NoticeClass::itemless_fail(cause),
                "cannot send",
                "hub.notice.trigger_unsendable",
                &json!({"provider": "Feishu", "account": "A", "error": "forbidden"}),
            )
            .unwrap();
            let manual_id = post(
                &store,
                WS,
                "system",
                NoticeClass::itemless_fail(NoticeCause::OutboxDead {
                    consumer_id: "test_uncoded",
                }),
                "uncoded fail",
            )
            .unwrap();
            close_cause(&store, WS, cause, NoticeCloseReason::Recovered).unwrap();
            let dismissed_cause = NoticeCause::HarnessUpgrade {
                node_id: "n_dismissed",
                harness_id: "codex",
            };
            post_coded(
                &store,
                WS,
                "system",
                NoticeClass::itemless_fail(dismissed_cause),
                "upgrade failed",
                "hub.node.harness_upgrade_failed",
                &json!({"node": "n1", "harness": "Codex", "versions": "1.0", "error": "net"}),
            )
            .unwrap();
            close_cause(&store, WS, dismissed_cause, NoticeCloseReason::Dismissed).unwrap();
            store
                .write(|w| crate::thread::close_notice(w, WS, &manual_id, None, crate::now()))
                .unwrap();
        });

        let counts = rec.0.lock().unwrap();
        let count_for = |code: &str, outcome: &str| -> u64 {
            let mut labels = BTreeMap::new();
            labels.insert("code".into(), code.into());
            labels.insert("outcome".into(), outcome.into());
            counts
                .get(&("steve_thread_notices_total".into(), labels))
                .copied()
                .unwrap_or(0)
        };
        assert_eq!(count_for("hub.notice.trigger_unsendable", "posted"), 1);
        assert_eq!(count_for("uncoded", "posted"), 1);
        assert_eq!(count_for("hub.node.harness_upgrade_failed", "posted"), 1);
        assert_eq!(
            count_for("hub.notice.trigger_unsendable", "closed_recovered"),
            1
        );
        assert_eq!(count_for("uncoded", "closed_recovered"), 0);
        assert_eq!(
            count_for("hub.node.harness_upgrade_failed", "closed_recovered"),
            0
        );
        drop(counts);

        let closed = store
            .read(|r| crate::thread::list_notices(r, WS, 10))
            .unwrap()
            .into_iter()
            .find(|n| n.code.as_deref() == Some("hub.node.harness_upgrade_failed"))
            .unwrap();
        assert_eq!(closed.closed_by.as_deref(), Some("dismissed"));
    }
}
