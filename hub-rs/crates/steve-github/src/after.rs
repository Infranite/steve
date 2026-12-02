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
    /// Deduplicated workspace notices (owned-PR CI failure summaries & consecutive default-branch
    /// infrastructure failure alerts).
    #[serde(default)]
    notices: Vec<OwnerNotice>,
}

/// A comment or review on a PR linked to an item, for that item.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PrSupplement {
    pub item: String,
    /// The signal's `external_id` (`comment:<id>`): a repeated delivery passes it on once.
    pub external_id: String,
    pub text: String,
}

/// A deduplicated notice posted to the workspace Steve thread (never spawns an item).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OwnerNotice {
    /// Stable dedupe key (`ci_owner:<pr>:<sha>:<checks>` or `ci_infra_streak:<repo>:<branch>:<key>`).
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
    if fx.signals.is_empty() && fx.supplements.is_empty() && fx.notices.is_empty() {
        return Ok(());
    }
    let a = After {
        connection: connection.into(),
        signals: std::mem::take(&mut fx.signals),
        supplements: std::mem::take(&mut fx.supplements),
        notices: std::mem::take(&mut fx.notices),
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
            for n in &a.notices {
                self.gh.post_notice_once(ws, &a.connection, n).await?;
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
    /// `gh_signal:<connection>:<external_id>`). A closed item does not take it; you are told instead.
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
        if let Err(e) = flow.core.supplement(ws, &s.item, &s.text, "auto").await {
            tracing::info!(item = %s.item, "PR comment not passed on: {e}");
            let note = format!(
                "{} 的 PR 有新评论，但它没有收下（{e}）：\n{}",
                s.item, s.text
            );
            flow.core
                .post_steve_message(ws, &note, serde_json::json!({}))
                .await?;
        }
        let (ws2, item) = (ws.to_string(), s.item.clone());
        store
            .write(move |tx| {
                steve_store::base::links::Links(tx).add(
                    &ws2,
                    &steve_store::base::links::NewLink::new(
                        steve_store::base::ObjRef::new("item", &item),
                        "from",
                        steve_store::base::ObjRef::new("gh_signal", &key),
                        "github",
                    ),
                )
            })
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Posts a workspace notice once per `(connection, external_id)` so outbox retries never
    /// duplicate owner CI summaries or maintainer infrastructure alerts. Claims the workspace-scoped
    /// dedupe link before posting so a crash after posting cannot send a duplicate on retry.
    async fn post_notice_once(
        &self,
        ws: &str,
        connection: &str,
        n: &OwnerNotice,
    ) -> Result<(), String> {
        let Some(flow) = self.flow() else {
            return Ok(());
        };
        let key = format!("{connection}:{}", n.external_id);
        let store = flow.store().clone();
        let (ws2, key2) = (ws.to_string(), key);
        let claimed = store
            .write(move |tx| {
                if steve_store::link_repo::subject_for_object(
                    tx,
                    &ws2,
                    "workspace",
                    "from",
                    "gh_notice",
                    &key2,
                )?
                .is_some()
                {
                    return Ok::<_, steve_store::StoreError>(false);
                }
                steve_store::base::links::Links(tx).add(
                    &ws2,
                    &steve_store::base::links::NewLink::new(
                        steve_store::base::ObjRef::new("workspace", &ws2),
                        "from",
                        steve_store::base::ObjRef::new("gh_notice", &key2),
                        "github",
                    ),
                )?;
                Ok(true)
            })
            .map_err(|e| e.to_string())?;
        if !claimed {
            return Ok(());
        }
        flow.core
            .post_steve_message(ws, &n.text, serde_json::json!({}))
            .await?;
        Ok(())
    }

    /// The outbox consumer of this module (registered by the Hub with its dispatcher).
    pub fn outbox_consumer(&self) -> Arc<dyn Consumer> {
        Arc::new(GitHubAfter { gh: self.clone() })
    }
}
