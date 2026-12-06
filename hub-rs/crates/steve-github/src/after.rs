//! Durable signals and PR supplements produced by GitHub synchronization.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use steve_modules::ApiError;
use steve_store::outbox::{self, Applied, ConsumeError, Consumer, Event, Since};

use crate::GitHub;
use crate::events::SignalEvent;
use crate::sync::Effects;

pub const TOPIC: &str = "github.after";
pub const VERSION: i64 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct After {
    connection: String,
    signals: Vec<SignalEvent>,
    /// After the signals: comments and reviews for the items of their PRs (absent before 2026-11-09).
    #[serde(default)]
    supplements: Vec<PrSupplement>,
}

/// A comment or review on a PR linked to an item, for that item.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PrSupplement {
    pub item: String,
    /// The signal's `external_id` (`comment:<id>`): a repeated delivery passes it on once.
    pub external_id: String,
    pub text: String,
}

/// Moves signals and supplements into the outbox, in `tx` (the transaction that changed
/// what they follow). Nothing when there are none.
pub(crate) fn emit(
    tx: &mut steve_store::W<'_>,
    ws: &str,
    connection: &str,
    fx: &mut Effects,
) -> Result<(), ApiError> {
    for id in &fx.gh {
        crate::events::emit(tx, ws, id);
    }
    if fx.signals.is_empty() && fx.supplements.is_empty() {
        return Ok(());
    }
    let a = After {
        connection: connection.into(),
        signals: std::mem::take(&mut fx.signals),
        supplements: std::mem::take(&mut fx.supplements),
    };
    let payload = serde_json::to_value(&a).map_err(|e| ApiError::Internal(e.to_string()))?;
    outbox::append(tx, ws, TOPIC, VERSION, &payload)?;
    Ok(())
}

/// The consumer of [`TOPIC`].
pub struct GitHubAfter {
    gh: GitHub,
}

impl GitHubAfter {
    pub const ID: &'static str = "github.after";
}

fn after(ev: &Event) -> Result<After, ConsumeError> {
    if ev.version != VERSION {
        return Err(ConsumeError::Reject(format!(
            "{} version {}",
            ev.topic, ev.version
        )));
    }
    serde_json::from_value(ev.payload.clone())
        .map_err(|e| ConsumeError::Reject(format!("{}: {e}", ev.topic)))
}

impl Consumer for GitHubAfter {
    fn id(&self) -> &'static str {
        Self::ID
    }

    fn topic(&self) -> &'static str {
        TOPIC
    }

    fn since(&self) -> Since {
        Since::Start
    }

    /// Delivers signals before supplements. The dispatcher
    /// runs consumers on a blocking thread of the Hub's runtime.
    fn effect(&self, ev: &Event) -> Result<(), ConsumeError> {
        let a = after(ev)?;
        let rt = tokio::runtime::Handle::try_current()
            .map_err(|_| ConsumeError::Retry("没有运行时".into()))?;
        rt.block_on(async {
            let ws = ev.workspace_id.as_str();
            let sink = self.gh.sink();
            for s in a.signals {
                sink.ingest(ws, &a.connection, s).await?;
            }
            for s in &a.supplements {
                self.gh.pass_on(ws, &a.connection, s).await?;
            }
            Ok::<(), String>(())
        })
        .map_err(ConsumeError::Retry)
    }

    fn apply(&self, _w: &mut steve_store::W<'_>, ev: &Event) -> Result<Applied, ConsumeError> {
        let a = after(ev)?;
        Ok(Applied::noted(format!("{} 个信号", a.signals.len())))
    }
}

impl GitHub {
    /// Passes a PR comment on to its item, once: done when the item already has it (a link from
    /// `gh_signal:<connection>:<external_id>`). A closed item does not take it; record an item-scoped
    /// typed warning notice atomically with the dedupe link instead of writing to the main thread.
    async fn pass_on(&self, ws: &str, connection: &str, s: &PrSupplement) -> Result<(), String> {
        let Some(flow) = self.flow() else {
            return Ok(());
        };
        let key = format!("{connection}:{}", s.external_id);
        let store = flow.store().clone();
        let (ws2, item, key2) = (ws.to_string(), s.item.clone(), key.clone());
        let done = store
            .read(|r| steve_store::link_repo::item_event_exists(r, &ws2, &item, "gh_signal", &key2))
            .map_err(|e| e.to_string())?;
        if done {
            return Ok(());
        }
        let undelivered = match flow.core.supplement(ws, &s.item, &s.text, "auto").await {
            Ok(()) => None,
            Err(e) => {
                tracing::info!(item = %s.item, "PR comment not passed on: {e}");
                Some(e.to_string())
            }
        };
        let (ws2, item, external_id, text) = (
            ws.to_string(),
            s.item.clone(),
            s.external_id.clone(),
            s.text.clone(),
        );
        let had_undelivered = undelivered.is_some();
        match store.write(move |tx| {
            if let Some(reason) = undelivered.as_deref() {
                let note = steve_i18n::t!(
                    "github.pr.comment_not_delivered",
                    item = item,
                    reason = reason,
                    text = text
                );
                let params = serde_json::json!({
                    "item": item,
                    "external_id": external_id,
                    "reason": reason,
                });
                steve_store::notify::notify_in_with_code(
                    tx,
                    &ws2,
                    "system",
                    "warn",
                    &note,
                    crate::ci_triage::PR_COMMENT_NOT_DELIVERED_NOTICE_CODE,
                    &params,
                    Some(&item),
                )?;
            }
            steve_store::base::links::Links(tx).add(
                &ws2,
                &steve_store::base::links::NewLink::new(
                    steve_store::base::ObjRef::new("item", &item),
                    "from",
                    steve_store::base::ObjRef::new("gh_signal", &key),
                    "github",
                ),
            )?;
            Ok::<_, steve_store::StoreError>(())
        }) {
            Ok(()) => {
                if had_undelivered {
                    crate::ci_triage::record_notice_metric(
                        crate::ci_triage::PR_COMMENT_NOT_DELIVERED_NOTICE_CODE,
                        "emitted",
                        "none",
                        1,
                    );
                }
                Ok(())
            }
            Err(e) => {
                if had_undelivered {
                    crate::ci_triage::record_notice_metric(
                        crate::ci_triage::PR_COMMENT_NOT_DELIVERED_NOTICE_CODE,
                        "write_failed",
                        "storage_error",
                        1,
                    );
                }
                Err(e.to_string())
            }
        }
    }

    /// The outbox consumer of this module (registered by the Hub with its dispatcher).
    pub fn outbox_consumer(&self) -> Arc<dyn Consumer> {
        Arc::new(GitHubAfter { gh: self.clone() })
    }
}
