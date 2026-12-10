//! The seams to the flow module: signals into `steve_flow::ingest`, the `gh_pr`
//! lookup of `item.link`, and the “PR 检查失败” template installed when the first repo is linked.
//!
//! S2's `item.link` only accepts its built-in methods, so this module registers an `item.link`
//! that accepts `by:"gh_pr"` too and hands every other method to S2's own action unchanged
//! ([`GhItemLink`]). For `gh_pr` the supplement is the spec's fixed text, so the agent knows to use
//! `steve_github_ci_log` and to hand off the branch update to the owner.

use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use steve_flow::flows::{self, NewFlow};
use steve_flow::nodes::action::{ItemLink, item_create_event};
use steve_flow::nodes::{NodeOutcome, Rule, RunCx};
use steve_flow::{Action, ActorRef, FlowCx, FlowResult, ItemFinder, RawEvent, SupplementError};
use steve_modules::ApiError;
use steve_store::base::ObjRef;
use steve_store::base::links::{self, LinkKey, NewLink};
use steve_types::ItemPhase;

use crate::GitHub;
use crate::events::{EventSink, SignalEvent};
use crate::link::FOLLOWS_PREDICATE;

/// The `item.link` method of this module: the item a PR event's `payload.item_id` names.
pub const BY: &str = "gh_pr";
/// `flows.origin` of the template.
pub const TEMPLATE_ORIGIN: &str = "template:github";
pub const TEMPLATE_NAME: &str = "PR 检查失败";
/// D2: a new issue becomes a suggestion (a proposed item the user starts).
pub const ISSUE_TEMPLATE_ORIGIN: &str = "template:github-issues";
pub const ISSUE_TEMPLATE_NAME: &str = "新 issue";

/// [`EventSink`] over S1: `RawEvent { source: "github", .. }` through the repo's connection.
pub struct FlowSink(pub Arc<dyn steve_flow::EventSink>);

#[async_trait]
impl EventSink for FlowSink {
    async fn ingest(&self, ws: &str, connection_id: &str, ev: SignalEvent) -> Result<(), String> {
        let mut raw = RawEvent::new(
            "github",
            ev.type_key,
            ev.external_id,
            ev.occurred,
            ev.summary,
        );
        raw.thread_key = ev.thread_key;
        raw.also = ev.also;
        raw.group_key = ev.group_key;
        raw.scope_ext_id = ev.scope_ext_id;
        raw.actor = ev.actor.map(|a| ActorRef::Handle {
            system: "github".into(),
            handle: a.login,
            display_name: None,
            signature_org: None,
        });
        raw.payload = ev.payload;
        raw.record_only = ev
            .record_only
            .then(|| steve_flow::ingest::LABEL_RECORD.to_owned());
        self.0
            .ingest(ws, Some(connection_id), raw)
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

/// `item.link {by:"gh_pr"}`: `payload.item_id` when that item still exists in the workspace.
pub struct GhPrFinder;

impl ItemFinder for GhPrFinder {
    fn find(
        &self,
        store: &steve_store::Store,
        ws: &str,
        event: &Value,
    ) -> FlowResult<Option<String>> {
        let Some(id) = event["payload"]["item_id"].as_str() else {
            return Ok(None);
        };
        store.read(|r| Ok(steve_store::item_repo::item_brief(r, ws, id)?.map(|_| id.to_string())))
    }
}

/// S2's `item.link` plus `by:"gh_pr"` (see the module docs).
pub struct GhItemLink;

const GH_PR_FALLBACK: &str = "by 为 gh_pr 时 fallback 只能是 none";
/// Link predicate deduplicating follow-up CI proposals for a closed item's `(pr_or_item, head_sha)`
/// via a unique-key reservation row in `links`.
const CLOSED_PR_CI_PREDICATE: &str = "gh_closed_pr_ci";
/// Constant object type/id on the reservation row so the `links` primary key
/// `(workspace_id, subject_type, subject_id, predicate, object_type, object_id)` enforces at most
/// one active claim or proposal per dedupe key across concurrent runs.
const CLOSED_PR_CI_CLAIM_KIND: &str = "gh_closed_pr_ci_claim";
const CLOSED_PR_CI_CLAIM_ID: &str = "claim";
/// Sentinel suffix used in dedupe keys when `head_sha` is missing so dedupe is never skipped.
const MISSING_HEAD_SHA_KEY: &str = "no_head_sha";
/// Maximum age of an uncommitted in-flight claim before a peer may take it over (crash recovery).
const CLOSED_PR_CI_CLAIM_STALE_MS: i64 = 60_000;
/// Maximum wall time a concurrent run waits for an in-flight claim holder before failing honestly.
const CLOSED_PR_CI_WAIT_TIMEOUT: Duration = Duration::from_secs(10);
/// Fallback poll cadence while waiting on an in-flight claim (for cross-process peers).
const CLOSED_PR_CI_WAIT_POLL: Duration = Duration::from_millis(25);
/// Counter metric recording GitHub PR link outcomes at the flow boundary.
const PR_LINK_METRIC: &str = "steve_github_pr_link_total";

/// Process-local wakeup broadcast when a closed-item CI claim commits or is released.
static CLOSED_PR_CI_NOTIFY: LazyLock<tokio::sync::Notify> = LazyLock::new(tokio::sync::Notify::new);

/// Persisted state stored in `links.props` for a `(workspace, dedupe_key)` reservation row.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum ClosedPrCiClaim {
    Claiming { claim_id: String, claimed_at: i64 },
    Proposed { proposal_id: String },
    ProposedDecision { decision_id: String },
}

enum ClaimAttempt {
    Claimed,
    Existing { proposal_id: String, phase: String },
    ExistingDecision { decision_id: String },
    SettledDismissed { decision_id: String },
    InFlight,
}

/// Locally synchronized pull request state from the `gh_prs` table referenced by a
/// `github.check_failed` signal (no live GitHub API call is performed here).
#[derive(Debug, Clone, PartialEq, Eq)]
enum StoredPrState {
    Merged {
        number: i64,
    },
    Closed {
        number: i64,
    },
    /// The event named an explicit PR (`thread_key = "pr:<id>"`) or repository+PR number
    /// (`group_key = "repo:<id>"` + `payload.number`), but no matching PR exists in the local
    /// workspace snapshot (e.g. repository unlinked or deleted). Fail closed.
    Missing {
        number: Option<i64>,
    },
    HeadSuperseded {
        number: i64,
    },
    Open {
        pr_id: Option<String>,
        number: Option<i64>,
        head_sha: Option<String>,
    },
}

fn non_empty_str(v: &Value) -> Option<String> {
    v.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// Resolves the pull request target against the locally synchronized `gh_prs` snapshot.
fn resolve_stored_pr_state(
    store: &steve_store::Store,
    ws: &str,
    ev: &Value,
) -> FlowResult<StoredPrState> {
    let event_head = non_empty_str(&ev["payload"]["head_sha"]);
    let event_number = ev["payload"]["number"].as_i64();
    let explicit_pr_id = ev["thread_key"]
        .as_str()
        .and_then(|k| k.strip_prefix("pr:"))
        .filter(|id| !id.is_empty());
    let explicit_repo_id = ev["group_key"]
        .as_str()
        .and_then(|k| k.strip_prefix("repo:"))
        .filter(|id| !id.is_empty());
    let has_explicit_target =
        explicit_pr_id.is_some() || (explicit_repo_id.is_some() && event_number.is_some());

    let pr = store.read::<_, steve_store::StoreError>(|r| {
        if let Some(pr_id) = explicit_pr_id
            && let Some(pr) = steve_store::github::pr_get(r, pr_id)?
            && pr.workspace_id == ws
        {
            return Ok(Some(pr));
        }
        if let (Some(repo_id), Some(number)) = (explicit_repo_id, event_number)
            && let Some(pr) = steve_store::github::pr_by_number(r, repo_id, number)?
            && pr.workspace_id == ws
        {
            return Ok(Some(pr));
        }
        Ok(None)
    })?;
    Ok(match pr {
        Some(pr) if pr.state == "merged" => StoredPrState::Merged { number: pr.number },
        Some(pr) if pr.state != "open" => StoredPrState::Closed { number: pr.number },
        Some(pr)
            if event_head
                .as_deref()
                .is_some_and(|head| !pr.head_sha.is_empty() && pr.head_sha != head) =>
        {
            StoredPrState::HeadSuperseded { number: pr.number }
        }
        Some(pr) => StoredPrState::Open {
            pr_id: Some(pr.id),
            number: Some(pr.number),
            head_sha: event_head.or_else(|| (!pr.head_sha.is_empty()).then_some(pr.head_sha)),
        },
        None if has_explicit_target => StoredPrState::Missing {
            number: event_number,
        },
        None => StoredPrState::Open {
            pr_id: None,
            number: event_number,
            head_sha: event_head,
        },
    })
}

fn closed_pr_ci_dedupe_key(
    item: &str,
    pr_id: Option<&str>,
    number: Option<i64>,
    head_sha: Option<&str>,
) -> String {
    let sha = head_sha
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(MISSING_HEAD_SHA_KEY);
    match (pr_id, number) {
        (Some(pid), _) => format!("pr:{pid}:{sha}"),
        (None, Some(n)) => format!("item:{item}:pr:{n}:{sha}"),
        (None, None) => format!("item:{item}:{sha}"),
    }
}

fn claim_link_key(dedupe_key: &str) -> LinkKey {
    LinkKey {
        subject: ObjRef::new("gh_pr_head", dedupe_key),
        predicate: CLOSED_PR_CI_PREDICATE.into(),
        object: ObjRef::new(CLOSED_PR_CI_CLAIM_KIND, CLOSED_PR_CI_CLAIM_ID),
    }
}

fn claim_props_value(claim: &ClosedPrCiClaim) -> Value {
    serde_json::to_value(claim).unwrap_or_else(|_| json!({}))
}

fn try_claim_closed_pr_ci(
    store: &steve_store::Store,
    ws: &str,
    dedupe_key: &str,
    claim_id: &str,
    now: i64,
) -> steve_store::Result<ClaimAttempt> {
    let key = claim_link_key(dedupe_key);
    let claiming_props = claim_props_value(&ClosedPrCiClaim::Claiming {
        claim_id: claim_id.to_owned(),
        claimed_at: now,
    });
    store.write(|tx| {
        if let Some(existing) = links::Links(tx).get(ws, &key)? {
            match serde_json::from_value::<ClosedPrCiClaim>(existing.props) {
                Ok(ClosedPrCiClaim::Proposed { proposal_id }) => {
                    if let Some((_, phase)) =
                        steve_store::item_repo::item_brief(tx, ws, &proposal_id)?
                    {
                        return Ok(ClaimAttempt::Existing { proposal_id, phase });
                    }
                    // The previously proposed item was deleted; atomically reclaim this slot so
                    // no orphan dedupe link blocks future CI failures on this head.
                    links::Links(tx).set_props(ws, &key, &claiming_props)?;
                    return Ok(ClaimAttempt::Claimed);
                }
                Ok(ClosedPrCiClaim::ProposedDecision { decision_id }) => {
                    match steve_store::item_proposal_repo::by_decision(tx, ws, &decision_id)? {
                        Some(row) if row.status == steve_store::ProposalStatus::Created => {
                            if let Some(pid) = row.item_id
                                && let Some((_, phase)) =
                                    steve_store::item_repo::item_brief(tx, ws, &pid)?
                            {
                                return Ok(ClaimAttempt::Existing {
                                    proposal_id: pid,
                                    phase,
                                });
                            }
                            links::Links(tx).set_props(ws, &key, &claiming_props)?;
                            return Ok(ClaimAttempt::Claimed);
                        }
                        Some(row) if row.status == steve_store::ProposalStatus::Open => {
                            if steve_store::decision_repo::get(tx, &decision_id)?
                                .is_some_and(|d| d.status == steve_types::DecisionStatus::Open)
                            {
                                return Ok(ClaimAttempt::ExistingDecision { decision_id });
                            }
                            links::Links(tx).set_props(ws, &key, &claiming_props)?;
                            return Ok(ClaimAttempt::Claimed);
                        }
                        Some(row) if row.status == steve_store::ProposalStatus::Dismissed => {
                            return Ok(ClaimAttempt::SettledDismissed { decision_id });
                        }
                        _ => {
                            links::Links(tx).set_props(ws, &key, &claiming_props)?;
                            return Ok(ClaimAttempt::Claimed);
                        }
                    }
                }
                Ok(ClosedPrCiClaim::Claiming { claimed_at, .. }) => {
                    if now.saturating_sub(claimed_at) >= CLOSED_PR_CI_CLAIM_STALE_MS {
                        links::Links(tx).set_props(ws, &key, &claiming_props)?;
                        return Ok(ClaimAttempt::Claimed);
                    }
                    return Ok(ClaimAttempt::InFlight);
                }
                Err(_) => {
                    links::Links(tx).set_props(ws, &key, &claiming_props)?;
                    return Ok(ClaimAttempt::Claimed);
                }
            }
        }
        let mut link = NewLink::new(
            key.subject.clone(),
            CLOSED_PR_CI_PREDICATE,
            key.object.clone(),
            "github",
        );
        link.props = claiming_props;
        if links::Links(tx).add(ws, &link)? {
            Ok(ClaimAttempt::Claimed)
        } else {
            Ok(ClaimAttempt::InFlight)
        }
    })
}

fn release_closed_pr_ci_claim(
    store: &steve_store::Store,
    ws: &str,
    dedupe_key: &str,
    claim_id: &str,
) {
    let key = claim_link_key(dedupe_key);
    let res = store.write::<_, steve_store::StoreError>(|tx| {
        if let Some(existing) = links::Links(tx).get(ws, &key)?
            && matches!(
                serde_json::from_value::<ClosedPrCiClaim>(existing.props),
                Ok(ClosedPrCiClaim::Claiming { claim_id: ref held, .. }) if held == claim_id
            )
        {
            links::Links(tx).remove(ws, &key)?;
        }
        Ok(())
    });
    if let Err(err) = res {
        tracing::warn!(dedupe_key = %dedupe_key, "release closed-item CI claim: {err}");
    }
    CLOSED_PR_CI_NOTIFY.notify_waiters();
}

fn write_closed_pr_ci_claim(
    tx: &mut steve_store::W<'_>,
    ws: &str,
    key: &LinkKey,
    props: &Value,
) -> steve_store::Result<()> {
    if !links::Links(tx).set_props(ws, key, props)? {
        let mut link = NewLink::new(
            key.subject.clone(),
            CLOSED_PR_CI_PREDICATE,
            key.object.clone(),
            "github",
        );
        link.props = props.clone();
        links::Links(tx).add(ws, &link)?;
        links::Links(tx).set_props(ws, key, props)?;
    }
    Ok(())
}

fn finalize_closed_pr_ci_claim(
    store: &steve_store::Store,
    ws: &str,
    dedupe_key: &str,
    proposal_id: &str,
    orig_item: &str,
    pr_id: Option<&str>,
) -> steve_store::Result<()> {
    let key = claim_link_key(dedupe_key);
    let props = claim_props_value(&ClosedPrCiClaim::Proposed {
        proposal_id: proposal_id.to_owned(),
    });
    let res = store.write::<_, steve_store::StoreError>(|tx| {
        write_closed_pr_ci_claim(tx, ws, &key, &props)?;
        links::Links(tx).add(
            ws,
            &NewLink::new(
                ObjRef::new("item", proposal_id),
                FOLLOWS_PREDICATE,
                ObjRef::new("item", orig_item),
                "sig",
            ),
        )?;
        if let Some(pid) = pr_id {
            links::Links(tx).add(
                ws,
                &NewLink::new(
                    ObjRef::new("item", proposal_id),
                    FOLLOWS_PREDICATE,
                    ObjRef::new("gh_pr", pid),
                    crate::link::LINK_SOURCE,
                ),
            )?;
        }
        Ok(())
    });
    CLOSED_PR_CI_NOTIFY.notify_waiters();
    res
}

fn finalize_closed_pr_ci_claim_decision(
    store: &steve_store::Store,
    ws: &str,
    dedupe_key: &str,
    decision_id: &str,
) -> steve_store::Result<()> {
    let key = claim_link_key(dedupe_key);
    let props = claim_props_value(&ClosedPrCiClaim::ProposedDecision {
        decision_id: decision_id.to_owned(),
    });
    let res = store
        .write::<_, steve_store::StoreError>(|tx| write_closed_pr_ci_claim(tx, ws, &key, &props));
    CLOSED_PR_CI_NOTIFY.notify_waiters();
    res
}

fn record_pr_link_outcome(outcome: &'static str) {
    metrics::counter!(PR_LINK_METRIC, "outcome" => outcome).increment(1);
}

fn ignored_pr_link(
    cx: &mut RunCx<'_>,
    metric_outcome: &'static str,
    reason: &'static str,
    label: String,
    item_id: Option<&str>,
) -> NodeOutcome {
    record_pr_link_outcome(metric_outcome);
    cx.effects.outcome = Some("ignored".into());
    cx.effects.reason = Some(reason.into());
    cx.effects.label = Some(label);
    NodeOutcome::next(json!({
        "found": item_id.is_some(),
        "ignored": true,
        "reason": reason,
        "item_id": item_id,
    }))
}

fn link_event_to_item(store: &steve_store::Store, ws: &str, item: &str, ev: &Value) {
    if let Some(e) = ev["id"].as_str() {
        let r = store.write(|tx| {
            links::Links(tx).add(
                ws,
                &NewLink::new(
                    ObjRef::new("item", item),
                    "from",
                    ObjRef::new("event", e),
                    "sig",
                ),
            )
        });
        if let Err(err) = r {
            tracing::warn!(item = %item, "item.link link: {err}");
        }
    }
}

fn closed_item_proposal_cfg(
    item: &str,
    project: Option<&str>,
    number: Option<i64>,
    ev: &Value,
) -> Value {
    let title = match number {
        Some(n) => steve_i18n::t!(
            "github.flow.closed_pr_proposal_title",
            number = n,
            item = item
        ),
        None => steve_i18n::t!("github.flow.closed_item_proposal_title", item = item),
    };
    let has_payload_repo = non_empty_str(&ev["payload"]["repo"]).is_some();
    let has_payload_sha = non_empty_str(&ev["payload"]["head_sha"]).is_some();
    // Interpolate trusted integer PR numbers directly so the prompt never renders an empty
    // `PR #` when `number` came from `gh_prs`, while keeping untrusted external GitHub fields
    // inside `{{...}}` placeholders so `item_create_event` quotes them as untrusted data.
    let goal = match (number, has_payload_repo, has_payload_sha) {
        (Some(n), true, true) => format!(
            "原事项 {item} 已结束，但关联 PR #{n}（{{{{event.payload.repo}}}}，提交 {{{{event.payload.head_sha}}}}）检查失败：{{{{event.summary}}}}。用 steve_github_read（action=\"ci_log\"）读日志后修复，修完请主人更新同一 PR 分支。"
        ),
        (Some(n), true, false) => format!(
            "原事项 {item} 已结束，但关联 PR #{n}（{{{{event.payload.repo}}}}）检查失败：{{{{event.summary}}}}。用 steve_github_read（action=\"ci_log\"）读日志后修复，修完请主人更新同一 PR 分支。"
        ),
        (Some(n), false, _) => format!(
            "原事项 {item} 已结束，但关联 PR #{n} 检查失败：{{{{event.summary}}}}。用 steve_github_read（action=\"ci_log\"）读日志后修复，修完请主人更新同一 PR 分支。"
        ),
        (None, _, _) => format!(
            "原事项 {item} 已结束，但关联 PR 检查失败：{{{{event.summary}}}}。用 steve_github_read（action=\"ci_log\"）读日志后修复，修完请主人更新同一 PR 分支。"
        ),
    };
    let mut cfg = json!({
        "action": "item.create",
        "title": title,
        "goal": goal,
    });
    if let Some(proj) = project.filter(|p| !p.trim().is_empty()) {
        cfg["project"] = json!(proj);
    }
    cfg
}

fn existing_proposal_outcome(
    cx: &mut RunCx<'_>,
    ws: &str,
    ev: &Value,
    item: &str,
    proposal_id: String,
    phase: String,
) -> NodeOutcome {
    link_event_to_item(cx.flow.store(), ws, &proposal_id, ev);
    cx.effects.item_id = Some(proposal_id.clone());
    if phase == ItemPhase::Closed.as_str() {
        record_pr_link_outcome("deduped_closed_proposal_handled");
        cx.effects.outcome = Some("ignored".into());
        cx.effects.reason = Some("item_closed_proposal_handled".into());
        cx.effects.label = Some(steve_i18n::t!(
            "github.flow.item_closed_proposal_handled",
            item = item,
            proposal = proposal_id
        ));
        return NodeOutcome::next(json!({
            "found": true,
            "ignored": true,
            "item_closed": true,
            "reason": "item_closed_proposal_handled",
            "previous_item_id": item,
            "item_id": proposal_id,
        }));
    }
    record_pr_link_outcome("deduped_closed_proposal");
    cx.effects.outcome = Some("linked".into());
    cx.effects.reason = Some("item_closed_existing_proposal".into());
    cx.effects.label = Some(steve_i18n::t!(
        "github.flow.item_closed_linked_proposal",
        item = item,
        proposal = proposal_id
    ));
    NodeOutcome::next(json!({
        "found": true,
        "item_closed": true,
        "deduped": true,
        "previous_item_id": item,
        "item_id": proposal_id,
    }))
}

fn existing_decision_outcome(
    cx: &mut RunCx<'_>,
    item: &str,
    decision_id: String,
    dismissed: bool,
) -> NodeOutcome {
    cx.effects.decision_id = Some(decision_id.clone());
    if dismissed {
        record_pr_link_outcome("deduped_closed_proposal_handled");
        cx.effects.outcome = Some("ignored".into());
        cx.effects.reason = Some("item_closed_proposal_handled".into());
        cx.effects.label = Some(steve_i18n::t!(
            "github.flow.item_closed_proposal_handled",
            item = item,
            proposal = decision_id
        ));
        return NodeOutcome::next(json!({
            "found": true,
            "ignored": true,
            "item_closed": true,
            "reason": "item_closed_proposal_handled",
            "previous_item_id": item,
            "decision_id": decision_id,
        }));
    }
    record_pr_link_outcome("deduped_closed_proposal");
    cx.effects.outcome = Some("linked".into());
    cx.effects.reason = Some("item_closed_existing_proposal".into());
    cx.effects.label = Some(steve_i18n::t!(
        "github.flow.item_closed_linked_proposal",
        item = item,
        proposal = decision_id
    ));
    NodeOutcome::next(json!({
        "found": true,
        "item_closed": true,
        "deduped": true,
        "previous_item_id": item,
        "decision_id": decision_id,
    }))
}

/// Handles a PR event whose linked item is already `Closed` (or closing/ending).
///
/// Closed items represent an explicit owner decision and are never reopened silently:
/// - for `github.check_failed` on an open PR's current head, atomically claims a unique
///   `(workspace, dedupe_key)` reservation row in `links` before proposing a follow-up item
///   (inheriting the ended item's project and staged with `follows` links to both the ended item
///   and source `gh_pr`), or links to the existing proposal if this commit was already
///   claimed/proposed;
/// - for non-check events, records an explicit `ignored` outcome.
async fn handle_closed_item(
    cx: &mut RunCx<'_>,
    input: &Value,
    ws: &str,
    ev: &Value,
    item: &str,
    project: Option<&str>,
    open_pr: Option<(Option<&str>, Option<i64>, Option<&str>)>,
) -> NodeOutcome {
    if ev["type"] != "github.check_failed" {
        return ignored_pr_link(
            cx,
            "ignored_item_closed",
            "item_closed",
            steve_i18n::t!("github.flow.item_closed_ignored", item = item),
            Some(item),
        );
    }
    let (pr_id, number, head_sha) =
        open_pr.unwrap_or((None, ev["payload"]["number"].as_i64(), None));
    let dedupe_key = closed_pr_ci_dedupe_key(item, pr_id, number, head_sha);
    let claim_id = steve_store::uid("ghc");
    let deadline = Instant::now() + CLOSED_PR_CI_WAIT_TIMEOUT;

    loop {
        let notified = CLOSED_PR_CI_NOTIFY.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let now = steve_store::now();
        match try_claim_closed_pr_ci(cx.flow.store(), ws, &dedupe_key, &claim_id, now) {
            Ok(ClaimAttempt::Claimed) => break,
            Ok(ClaimAttempt::Existing { proposal_id, phase }) => {
                return existing_proposal_outcome(cx, ws, ev, item, proposal_id, phase);
            }
            Ok(ClaimAttempt::ExistingDecision { decision_id }) => {
                return existing_decision_outcome(cx, item, decision_id, false);
            }
            Ok(ClaimAttempt::SettledDismissed { decision_id }) => {
                return existing_decision_outcome(cx, item, decision_id, true);
            }
            Ok(ClaimAttempt::InFlight) => {
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    record_pr_link_outcome("failed");
                    return NodeOutcome::Fail("closed_item_proposal_claim_timeout".into());
                };
                let _ = tokio::time::timeout(remaining.min(CLOSED_PR_CI_WAIT_POLL), notified).await;
            }
            Err(e) => {
                record_pr_link_outcome("failed");
                return NodeOutcome::Fail(e.to_string());
            }
        }
    }

    cx.pending_links.push(steve_store::PendingLinkSpec {
        predicate: FOLLOWS_PREDICATE.into(),
        object_kind: "item".into(),
        object_id: item.to_owned(),
        props: json!({}),
        source: "sig".into(),
        confidence: 1.0,
    });
    if let Some(pid) = pr_id {
        cx.pending_links.push(steve_store::PendingLinkSpec {
            predicate: FOLLOWS_PREDICATE.into(),
            object_kind: "gh_pr".into(),
            object_id: pid.to_owned(),
            props: json!({}),
            source: crate::link::LINK_SOURCE.into(),
            confidence: 1.0,
        });
    }

    let cfg = closed_item_proposal_cfg(item, project, number, ev);
    let created = item_create_event(cx, &cfg, input).await;
    match created {
        NodeOutcome::Next { .. } => {
            if let Some(proposal_id) = cx.effects.item_id.clone() {
                if let Err(err) = finalize_closed_pr_ci_claim(
                    cx.flow.store(),
                    ws,
                    &dedupe_key,
                    &proposal_id,
                    item,
                    pr_id,
                ) {
                    release_closed_pr_ci_claim(cx.flow.store(), ws, &dedupe_key, &claim_id);
                    record_pr_link_outcome("failed");
                    return NodeOutcome::Fail(format!("closed_item_proposal_link_failed: {err}"));
                }
                record_pr_link_outcome("proposed_item_closed");
                cx.effects.outcome = Some("item".into());
                cx.effects.reason = Some("item_closed_proposed".into());
                cx.effects.label = Some(steve_i18n::t!(
                    "github.flow.item_closed_proposed",
                    item = item,
                    proposal = proposal_id
                ));
                NodeOutcome::next(json!({
                    "found": true,
                    "item_closed": true,
                    "previous_item_id": item,
                    "item_id": proposal_id,
                }))
            } else if let Some(decision_id) = cx.effects.decision_id.clone() {
                if let Err(err) = finalize_closed_pr_ci_claim_decision(
                    cx.flow.store(),
                    ws,
                    &dedupe_key,
                    &decision_id,
                ) {
                    release_closed_pr_ci_claim(cx.flow.store(), ws, &dedupe_key, &claim_id);
                    record_pr_link_outcome("failed");
                    return NodeOutcome::Fail(format!("closed_item_proposal_link_failed: {err}"));
                }
                record_pr_link_outcome("proposed_item_closed");
                cx.effects.outcome = Some("item".into());
                cx.effects.reason = Some("item_closed_proposed".into());
                cx.effects.decision_id = Some(decision_id.clone());
                cx.effects.label = Some(steve_i18n::t!(
                    "github.flow.item_closed_proposed",
                    item = item,
                    proposal = decision_id
                ));
                NodeOutcome::next(json!({
                    "found": true,
                    "item_closed": true,
                    "previous_item_id": item,
                    "decision_id": decision_id,
                }))
            } else if cx.effects.outcome.as_deref() == Some("recorded") {
                release_closed_pr_ci_claim(cx.flow.store(), ws, &dedupe_key, &claim_id);
                let label = cx.effects.label.take().unwrap_or_else(|| "只记录".into());
                ignored_pr_link(cx, "ignored_recorded", "item_closed_recorded", label, None)
            } else {
                release_closed_pr_ci_claim(cx.flow.store(), ws, &dedupe_key, &claim_id);
                record_pr_link_outcome("failed");
                NodeOutcome::Fail("closed_item_proposal_missing_id".into())
            }
        }
        other => {
            release_closed_pr_ci_claim(cx.flow.store(), ws, &dedupe_key, &claim_id);
            record_pr_link_outcome("failed");
            other
        }
    }
}

/// The supplement for a PR whose checks failed.
pub fn check_failed_text(payload: &Value) -> String {
    let names: Vec<&str> = payload["failed"]
        .as_array()
        .map(|a| a.iter().filter_map(|f| f["name"].as_str()).collect())
        .unwrap_or_default();
    format!(
        "PR #{} 的检查失败：{}。用 steve_github_ci_log 读日志后修复，修完请主人更新同一 PR 分支。",
        payload["number"],
        names.join("、")
    )
}

#[async_trait]
impl Action for GhItemLink {
    fn name(&self) -> &'static str {
        "item.link"
    }
    fn validate(&self, cfg: &Value) -> Result<(), String> {
        if cfg["by"] != BY {
            return ItemLink.validate(cfg);
        }
        match cfg["fallback"].as_str().unwrap_or("none") {
            "none" => Ok(()),
            _ => Err(GH_PR_FALLBACK.into()),
        }
    }
    fn rules(&self) -> Vec<Rule> {
        let mut v = ItemLink.rules();
        v.push(Rule::new(
            &[],
            format!("by 也可以是 {BY}（按 PR 找事项），这时 {GH_PR_FALLBACK}"),
        ));
        v
    }
    fn outcome(&self) -> Option<&'static str> {
        Some("linked")
    }
    async fn run(&self, cx: &mut RunCx<'_>, cfg: &Value, input: &Value) -> NodeOutcome {
        if cfg["by"] != BY {
            return ItemLink.run(cx, cfg, input).await;
        }
        let ev = cx.event().clone();
        let ws = cx.ws().to_string();
        let is_check_failed = ev["type"] == "github.check_failed";
        let open_pr = if is_check_failed {
            let state = match resolve_stored_pr_state(cx.flow.store(), &ws, &ev) {
                Ok(state) => state,
                Err(e) => {
                    record_pr_link_outcome("failed");
                    return NodeOutcome::Fail(e.to_string());
                }
            };
            match state {
                StoredPrState::Merged { number } => {
                    return ignored_pr_link(
                        cx,
                        "ignored_pr_merged",
                        "pr_merged",
                        steve_i18n::t!("github.flow.pr_merged_ignored", number = number),
                        ev["payload"]["item_id"].as_str(),
                    );
                }
                StoredPrState::Closed { number } => {
                    return ignored_pr_link(
                        cx,
                        "ignored_pr_closed",
                        "pr_closed",
                        steve_i18n::t!("github.flow.pr_closed_ignored", number = number),
                        ev["payload"]["item_id"].as_str(),
                    );
                }
                StoredPrState::Missing { number } => {
                    let label = match number {
                        Some(n) => steve_i18n::t!("github.flow.pr_missing_ignored", number = n),
                        None => steve_i18n::t!("github.flow.pr_missing_no_number_ignored"),
                    };
                    return ignored_pr_link(
                        cx,
                        "ignored_pr_missing",
                        "pr_missing",
                        label,
                        ev["payload"]["item_id"].as_str(),
                    );
                }
                StoredPrState::HeadSuperseded { number } => {
                    return ignored_pr_link(
                        cx,
                        "ignored_head_superseded",
                        "head_superseded",
                        steve_i18n::t!("github.flow.pr_head_superseded", number = number),
                        ev["payload"]["item_id"].as_str(),
                    );
                }
                StoredPrState::Open {
                    pr_id,
                    number,
                    head_sha,
                } => Some((pr_id, number, head_sha)),
            }
        } else {
            None
        };

        let found = cx.flow.finders.find(cx.flow.store(), &ws, BY, &ev);
        let item = match found {
            Ok(Some(i)) => i,
            Ok(None) => {
                record_pr_link_outcome("not_found");
                cx.effects.label = Some("没有找到对应的事项".into());
                return NodeOutcome::next(json!({ "found": false }));
            }
            Err(e) => {
                record_pr_link_outcome("failed");
                return NodeOutcome::Fail(e.to_string());
            }
        };
        let item_meta = match cx.flow.store().items().get(&item) {
            Ok(row) => row.filter(|r| r.workspace_id == ws),
            Err(e) => {
                record_pr_link_outcome("failed");
                return NodeOutcome::Fail(e.to_string());
            }
        };
        let project = item_meta.as_ref().and_then(|r| r.project_id.clone());
        let open_refs = open_pr
            .as_ref()
            .map(|(pid, num, sha)| (pid.as_deref(), *num, sha.as_deref()));

        if item_meta
            .as_ref()
            .is_some_and(|row| row.phase == ItemPhase::Closed)
        {
            return handle_closed_item(cx, input, &ws, &ev, &item, project.as_deref(), open_refs)
                .await;
        }

        let text = if is_check_failed {
            check_failed_text(&ev["payload"])
        } else {
            format!("GitHub：{}", ev["summary"].as_str().unwrap_or(""))
        };
        match cx.flow.core.supplement(&ws, &item, &text, "auto").await {
            Ok(()) => {}
            Err(SupplementError::ItemClosed(_)) => {
                return handle_closed_item(
                    cx,
                    input,
                    &ws,
                    &ev,
                    &item,
                    project.as_deref(),
                    open_refs,
                )
                .await;
            }
            Err(SupplementError::Other(e)) => {
                record_pr_link_outcome("failed");
                return NodeOutcome::Fail(format!("补充到 {item} 失败：{e}"));
            }
        }
        link_event_to_item(cx.flow.store(), &ws, &item, &ev);
        record_pr_link_outcome("linked");
        cx.effects.outcome = Some("linked".into());
        cx.effects.label = Some(format!("关联到 {item}"));
        cx.effects.item_id = Some(item.clone());
        NodeOutcome::next(json!({ "found": true, "item_id": item }))
    }
}

/// The template graph (原型 r5): a failed check on a PR linked to an item whose repo says
/// `ci_fail=supplement` → supplement the item; a failure on the default branch → a suggestion (a
/// proposed item, D2); a linked PR with `ci_fail=signal` → nothing beyond the signal.
pub fn template_graph() -> Value {
    json!({
        "nodes": [
            {"id": "t", "kind": "trigger", "title": "检查失败",
             "config": {"source": "github", "types": ["github.check_failed"]}},
            {"id": "f", "kind": "filter", "title": "有没有关联事项",
             "config": {"rules": [
                 {"label": "交给事项", "when": "event.payload.item_id != null and event.payload.ci_fail == 'supplement'"},
                 {"label": "主干", "when": "event.payload.item_id == null"}
             ], "else_label": "只记录"}},
            {"id": "l", "kind": "action", "title": "送补充给事项",
             "config": {"action": "item.link", "by": BY, "fallback": "none"}},
            {"id": "n", "kind": "action", "title": "建议去修",
             "config": {"action": "item.create", "title": "主干检查失败：{{event.summary}}"}}
        ],
        "edges": [
            {"from": "t", "to": "f"},
            {"from": "f", "to": "l", "label": "交给事项"},
            {"from": "f", "to": "n", "label": "主干"}
        ]
    })
}

/// D2: a new issue on a linked repository → a suggestion card (a proposed item, its text quoted as
/// untrusted). The user starts it; set the node's mode to `start` to have Steve start such items
/// itself. Nothing accepts a GitHub-sourced proposal on your behalf.
pub fn issue_template_graph() -> Value {
    json!({
        "nodes": [
            {"id": "t", "kind": "trigger", "title": "新 issue",
             "config": {"source": "github", "types": ["github.issue_opened"]}},
            {"id": "c", "kind": "action", "title": "建议处理",
             "config": {"action": "item.create", "title": "{{event.summary}}"}}
        ],
        "edges": [{"from": "t", "to": "c"}]
    })
}

/// `flows.origin` of the built-in PR automated review, bounded rework, and merge flow.
pub const REVIEW_MERGE_FLOW: &str = "plugin:github:pr-review-merge";

impl GitHub {
    /// The flow module (template install). Unset: no template.
    pub fn set_flow(&self, f: Arc<FlowCx>) {
        *self.0.flow.write().unwrap_or_else(|e| e.into_inner()) = Some(f);
        // workspaces with repositories from before a template existed get it once (D2)
        let wss: Vec<String> = self
            .store()
            .read(|r| steve_store::github::repo_workspaces(r))
            .unwrap_or_default();
        for ws in wss {
            match self.install_template(&ws, "steve") {
                Ok(Some(f)) => {
                    tracing::info!(flow = %f, ws = %ws, "github flow template installed")
                }
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!(error = %e, ws = %ws, "github flow template not installed")
                }
            }
        }
    }

    pub(crate) fn flow(&self) -> Option<Arc<FlowCx>> {
        self.0
            .flow
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Installs “PR 检查失败” (enabled, `origin=template:github`) unless the workspace ever had it
    /// (a deleted template stays deleted). Returns the new flow's id.
    pub fn install_template(&self, ws: &str, actor: &str) -> Result<Option<String>, ApiError> {
        let checks = self.install_one(
            ws,
            actor,
            TEMPLATE_ORIGIN,
            TEMPLATE_NAME,
            "关联事项的 PR 检查失败时，把失败的检查送给事项去修；主干失败时提一个建议事项。",
            template_graph(),
        )?;
        let review_merge = self.install_one(
            ws,
            actor,
            REVIEW_MERGE_FLOW,
            "PR 自动评审与合并",
            "PR 在当前 head 上 CI 通过后，自动分派独立评审 Bot 评审，通过并在门禁绿灯时自动合并，不通过则评论并在上限内自动返工。",
            steve_flow::change_request::review_merge_graph(),
        )?;
        Ok(checks.or(review_merge))
    }

    /// One template, unless the workspace ever had it (a deleted template stays deleted).
    fn install_one(
        &self,
        ws: &str,
        actor: &str,
        origin: &'static str,
        name: &'static str,
        description: &'static str,
        graph: Value,
    ) -> Result<Option<String>, ApiError> {
        let Some(flow) = self.flow() else {
            return Ok(None);
        };
        let graph = steve_flow::graph::validate(&graph, &flow.nodes).map_err(ApiError::rule)?;
        let now = self.now();
        self.store().write(|tx| {
            if steve_store::flow_repo::has_origin(tx, ws, origin)? {
                return Ok(None);
            }
            let id = flows::create(
                tx,
                ws,
                actor,
                &NewFlow {
                    kind: "flow",
                    name,
                    description,
                    graph: &graph,
                    origin,
                    origin_label: flows::origin_label(origin),
                    enabled: true,
                },
                now,
            )?;
            Ok(Some(id))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use steve_flow::testkit::FakeCore;
    use steve_flow::{EventSink as _, FlowSetup, GraphEngine};
    use steve_modules::Clock as _;
    use steve_modules::testkit::{TestEnv, WS};

    /// Wraps `FakeCore`, forcing `supplement` to return `SupplementError::ItemClosed` to simulate
    /// an item closing concurrently between pre-check and supplement execution.
    struct RaceCloseCore(Arc<FakeCore>);

    #[async_trait]
    impl steve_flow::Core for RaceCloseCore {
        async fn create_item(&self, req: steve_flow::ItemRequest) -> Result<String, String> {
            self.0.create_item(req).await
        }
        async fn submit_item_candidate(
            &self,
            req: steve_flow::ports::ItemCandidateRequest,
        ) -> Result<steve_types::IntakeOutcome, String> {
            self.0.submit_item_candidate(req).await
        }
        async fn pause_item(&self, ws: &str, item_id: &str) -> Result<(), String> {
            self.0.pause_item(ws, item_id).await
        }
        async fn resume_item(&self, ws: &str, item_id: &str) -> Result<(), String> {
            self.0.resume_item(ws, item_id).await
        }
        async fn digest_text(&self, ws: &str) -> Result<String, String> {
            self.0.digest_text(ws).await
        }
        async fn supplement(
            &self,
            _ws: &str,
            _item_id: &str,
            _text: &str,
            _mode: &str,
        ) -> Result<(), SupplementError> {
            Err(SupplementError::ItemClosed("concurrently closed".into()))
        }
        async fn start_scope_session(
            &self,
            req: steve_flow::ScopeSessionRequest,
        ) -> Result<String, steve_flow::ScopeSessionError> {
            self.0.start_scope_session(req).await
        }
        async fn send_scope_session_message(
            &self,
            ws: &str,
            session_id: &str,
            text: &str,
            actor: &str,
        ) -> Result<(), steve_flow::ScopeSessionError> {
            self.0
                .send_scope_session_message(ws, session_id, text, actor)
                .await
        }
        async fn end_scope_session(
            &self,
            ws: &str,
            session_id: &str,
        ) -> Result<(), steve_flow::ScopeSessionError> {
            self.0.end_scope_session(ws, session_id).await
        }
        async fn spawn_scope_item_task(
            &self,
            req: steve_flow::SpawnScopeItemTask,
        ) -> Result<steve_flow::ScopeTaskCreated, steve_types::ScopeTaskError> {
            self.0.spawn_scope_item_task(req).await
        }
        async fn drop_item(
            &self,
            ws: &str,
            item_id: &str,
            actor: &str,
        ) -> Result<(), steve_types::ScopeTaskError> {
            self.0.drop_item(ws, item_id, actor).await
        }
        async fn route_scope_turn(
            &self,
            req: steve_flow::ScopeRouteRequest,
        ) -> Result<steve_flow::ScopeRouteOutcome, steve_flow::ScopeRouteError> {
            self.0.route_scope_turn(req).await
        }
    }

    #[tokio::test]
    async fn concurrent_item_close_during_supplement_falls_back_to_proposal() {
        let fake = Arc::new(FakeCore::default());
        let racing = Arc::new(RaceCloseCore(fake.clone()));
        let setup = FlowSetup::new(racing)
            .item_finder(BY, Arc::new(GhPrFinder))
            .action(Arc::new(GhItemLink));
        let env = TestEnv::new(|r| setup.register(r));
        *fake.store.lock().expect("lock") = Some(env.store().clone());
        steve_store::testkit::flow::seed_workspace(env.store()).expect("seed");
        let flow = setup.build(env.modules.clone(), Arc::new(GraphEngine));

        // Seed an OPEN item ST-1 so pre-check sees it open, then RaceCloseCore returns ItemClosed.
        let item_id = steve_store::testkit::flow::create_item(
            env.store(),
            steve_store::testkit::flow::FixtureItem {
                ws: WS,
                title: "Open then closed concurrently",
                bot: "steve",
                project: Some("prj_a"),
                source: ("GitHub", steve_types::ItemSourceKind::Sig),
                requester: None,
                tag_ids: &[],
                propose: false,
                accept_auto: false,
            },
        )
        .expect("seed item");
        assert_eq!(item_id, "ST-1");

        let graph = steve_flow::graph::validate(&template_graph(), &flow.nodes).expect("graph");
        env.store()
            .write::<_, ApiError>(|tx| {
                flows::create(
                    tx,
                    WS,
                    "steve",
                    &NewFlow {
                        kind: "flow",
                        name: TEMPLATE_NAME,
                        description: "test",
                        graph: &graph,
                        origin: TEMPLATE_ORIGIN,
                        origin_label: "template",
                        enabled: true,
                    },
                    env.clock.now(),
                )?;
                Ok(())
            })
            .expect("create flow");

        let mut ev = RawEvent::new(
            "github",
            "github.check_failed",
            "checks:race:sha1",
            env.clock.now(),
            "acme/demo · PR #7 检查失败：ci-gate",
        );
        ev.payload = json!({
            "repo": "acme/demo",
            "number": 7,
            "title": "Fix bug",
            "url": "https://github.com/acme/demo/pull/7",
            "head_ref": "feat/fix",
            "head_sha": "1111111111111111111111111111111111111111",
            "item_id": item_id,
            "failed": [{"name": "ci-gate", "job_id": 1, "url": ""}],
            "ci_fail": "supplement",
        });
        let ingested = flow.ingest(WS, None, ev).await.expect("ingest");
        let event_id = ingested.id().expect("event id").to_string();

        let viewer = steve_store::base::Viewer::bare(WS, "me");
        let mut settled = None;
        for _ in 0..80 {
            flow.run_followups().await;
            let row = env
                .store()
                .read::<_, steve_store::StoreError>(|r| {
                    steve_flow::signals::own(r, &viewer, &event_id)
                })
                .expect("signal");
            if row.outcome != "pending" {
                settled = Some(row);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        let row = settled.expect("signal settled");
        assert_eq!(
            row.outcome, "item",
            "label={} reason={}",
            row.label, row.reason
        );
        assert_eq!(
            row.reason, "item_closed_proposed",
            "outcome={} label={}",
            row.outcome, row.label
        );
        let candidates = fake.candidates();
        assert!(fake.created().is_empty(), "{:?}", fake.created());
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].project.as_deref(), Some("prj_a"));
        assert!(row.decision.is_some());
    }

    fn seed_pr_row(
        store: &steve_store::Store,
        pr_id: &str,
        repo_id: &str,
        number: i64,
        state: &str,
        head_sha: &str,
        item_id: Option<&str>,
    ) {
        let now = 1_700_000_000_000;
        store
            .write::<_, steve_store::StoreError>(|tx| {
                let repo = steve_store::github::RepoRow {
                    id: repo_id.into(),
                    workspace_id: WS.into(),
                    connection_id: "con_gh".into(),
                    gh_id: 1001,
                    owner: "acme".into(),
                    name: "demo".into(),
                    full_name: "acme/demo".into(),
                    private: false,
                    default_branch: "main".into(),
                    project_id: Some("prj_a".into()),
                    ingest: "app".into(),
                    hook_id: None,
                    settings: json!({"ci_fail": "supplement"}),
                    poll_state: json!({}),
                    last_delivery: None,
                    enabled: true,
                    revision: 1,
                    created: now,
                    updated: now,
                };
                if steve_store::github::repo_get(tx, repo_id)?.is_none() {
                    let party = tx
                        .contacts()
                        .insert(WS, &steve_store::NewParty::new("org", "Acme", "usr_dev"))?;
                    let account = steve_store::Accounts(tx).insert(
                        WS,
                        &steve_store::account_rows::NewAccount {
                            system_id: "github".into(),
                            family: "github".into(),
                            party_id: party.id,
                            kind: "app_bot".into(),
                            handle: "steve-test[bot]".into(),
                            handle_display: "steve-test[bot]".into(),
                            display_name: "steve-test[bot]".into(),
                            verified: true,
                            confidence: 1.0,
                            source: "connect".into(),
                            source_label: String::new(),
                        },
                    )?;
                    steve_store::Connections(tx).insert(&steve_store::ConnRow {
                        id: "con_gh".into(),
                        workspace_id: WS.into(),
                        account_id: account.id,
                        adapter: crate::adapters::github_app::ID.into(),
                        auth: "none".into(),
                        granted_scopes: vec![],
                        caps: vec![],
                        disabled_caps: vec![],
                        credential_item: None,
                        status: "ok".into(),
                        health: Default::default(),
                        config: json!({}),
                        last_sync: None,
                        created_by: "usr_dev".into(),
                        revision: 1,
                        created: now,
                        updated: now,
                    })?;
                    steve_store::github::insert_repo(tx, &repo)?;
                }
                steve_store::github::upsert_pr(
                    tx,
                    &steve_store::github::PrRow {
                        id: pr_id.into(),
                        workspace_id: WS.into(),
                        repo_id: repo_id.into(),
                        number,
                        gh_id: 5000 + number,
                        title: format!("PR #{number}"),
                        url: format!("https://github.com/acme/demo/pull/{number}"),
                        state: state.into(),
                        draft: false,
                        head_ref: "feat/demo".into(),
                        head_sha: head_sha.into(),
                        base_ref: "main".into(),
                        author_login: "alice".into(),
                        author_account_id: None,
                        opened_by: "other".into(),
                        body_excerpt: String::new(),
                        checks_state: "failure".into(),
                        review_state: "none".into(),
                        mergeable: None,
                        item_id: item_id.map(str::to_owned),
                        link_source: item_id.map(|_| "branch".into()),
                        created: now,
                        updated: now,
                        merged_at: (state == "merged").then_some(now),
                        closed_at: (state != "open").then_some(now),
                    },
                )
            })
            .expect("seed pr");
    }

    async fn wait_signal_settled(
        env: &TestEnv,
        flow: &std::sync::Arc<FlowCx>,
        event_id: &str,
    ) -> steve_store::SignalRow {
        let viewer = steve_store::base::Viewer::bare(WS, "me");
        for _ in 0..80 {
            flow.run_followups().await;
            let row = env
                .store()
                .read::<_, steve_store::StoreError>(|r| {
                    steve_flow::signals::own(r, &viewer, event_id)
                })
                .expect("signal");
            if row.outcome != "pending" {
                return row;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        panic!("signal {event_id} did not settle");
    }

    #[tokio::test]
    async fn closed_item_pr_check_failed_proposes_dedupes_and_ignores_stale_prs() {
        let fake = Arc::new(FakeCore::default());
        let setup = FlowSetup::new(fake.clone())
            .item_finder(BY, Arc::new(GhPrFinder))
            .action(Arc::new(GhItemLink));
        let env = TestEnv::new(|r| setup.register(r));
        *fake.store.lock().expect("lock") = Some(env.store().clone());
        steve_store::testkit::flow::seed_workspace(env.store()).expect("seed");
        let flow = setup.build(env.modules.clone(), Arc::new(GraphEngine));

        let item_id = steve_store::testkit::flow::create_item(
            env.store(),
            steve_store::testkit::flow::FixtureItem {
                ws: WS,
                title: "Finished delivery",
                bot: "steve",
                project: Some("prj_a"),
                source: ("GitHub", steve_types::ItemSourceKind::Sig),
                requester: None,
                tag_ids: &[],
                propose: false,
                accept_auto: false,
            },
        )
        .expect("seed item");
        steve_store::testkit::flow::set_item_phase(env.store(), &item_id, ItemPhase::Closed)
            .expect("close item");

        let graph = steve_flow::graph::validate(&template_graph(), &flow.nodes).expect("graph");
        env.store()
            .write::<_, ApiError>(|tx| {
                flows::create(
                    tx,
                    WS,
                    "steve",
                    &NewFlow {
                        kind: "flow",
                        name: TEMPLATE_NAME,
                        description: "test",
                        graph: &graph,
                        origin: TEMPLATE_ORIGIN,
                        origin_label: "template",
                        enabled: true,
                    },
                    env.clock.now(),
                )?;
                Ok(())
            })
            .expect("create flow");

        let sha1 = "1111111111111111111111111111111111111111";
        let sha2 = "2222222222222222222222222222222222222222";
        seed_pr_row(
            env.store(),
            "ghp_1",
            "ghr_1",
            42,
            "open",
            sha1,
            Some(&item_id),
        );

        let make_ev = |ext: &str, head: &str| {
            let mut ev = RawEvent::new(
                "github",
                "github.check_failed",
                ext,
                env.clock.now(),
                "acme/demo · PR #42 检查失败：ci-gate",
            );
            ev.thread_key = Some("pr:ghp_1".into());
            ev.group_key = Some("repo:ghr_1".into());
            ev.payload = json!({
                "repo": "acme/demo",
                "number": 42,
                "title": "PR #42",
                "url": "https://github.com/acme/demo/pull/42",
                "head_ref": "feat/demo",
                "head_sha": head,
                "item_id": item_id,
                "failed": [{"name": "ci-gate", "job_id": 1, "url": ""}],
                "ci_fail": "supplement",
            });
            ev
        };

        // 1) Open PR on current head + closed item -> opens 1 itemless proposal in same project + staged follows links.
        let id1 = flow
            .ingest(WS, None, make_ev("e1", sha1))
            .await
            .unwrap()
            .id()
            .unwrap()
            .to_string();
        let row1 = wait_signal_settled(&env, &flow, &id1).await;
        assert_eq!(row1.outcome, "item");
        assert_eq!(row1.reason, "item_closed_proposed");
        let decision1 = row1.decision.clone().expect("proposal decision id");
        assert!(row1.item.is_none());
        assert!(fake.created().is_empty());
        let candidates = fake.candidates();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].project.as_deref(), Some("prj_a"));
        assert!(candidates[0].links.iter().any(|l| {
            l.predicate == FOLLOWS_PREDICATE && l.object_kind == "item" && l.object_id == item_id
        }));
        assert!(candidates[0].links.iter().any(|l| {
            l.predicate == FOLLOWS_PREDICATE && l.object_kind == "gh_pr" && l.object_id == "ghp_1"
        }));
        assert!(
            fake.calls()
                .iter()
                .all(|c| !matches!(c, steve_flow::testkit::CoreCall::Supplement { .. }))
        );

        // 2) Second failure on SAME head while proposal is open -> deduplicated as `linked`.
        let id2 = flow
            .ingest(WS, None, make_ev("e2", sha1))
            .await
            .unwrap()
            .id()
            .unwrap()
            .to_string();
        let row2 = wait_signal_settled(&env, &flow, &id2).await;
        assert_eq!(row2.outcome, "linked");
        assert_eq!(row2.reason, "item_closed_existing_proposal");
        assert_eq!(row2.decision.as_deref(), Some(decision1.as_str()));
        assert_eq!(fake.candidates().len(), 1);

        // 3) Once that proposal is dismissed, another failure on the SAME head settles as `ignored`.
        env.store()
            .write::<_, steve_store::StoreError>(|tx| {
                let prp = steve_store::item_proposal_repo::by_decision(tx, WS, &decision1)?
                    .expect("proposal row");
                steve_store::item_proposal_repo::mark_status(
                    tx,
                    WS,
                    &prp.id,
                    steve_store::ProposalStatus::Dismissed,
                )?;
                Ok(())
            })
            .expect("dismiss proposal");
        let id3 = flow
            .ingest(WS, None, make_ev("e3", sha1))
            .await
            .unwrap()
            .id()
            .unwrap()
            .to_string();
        let row3 = wait_signal_settled(&env, &flow, &id3).await;
        assert_eq!(row3.outcome, "ignored");
        assert_eq!(row3.reason, "item_closed_proposal_handled");
        assert_eq!(fake.candidates().len(), 1);

        // 4) Stale failure for sha1 after PR advances to sha2 -> ignored with `head_superseded`.
        seed_pr_row(
            env.store(),
            "ghp_1",
            "ghr_1",
            42,
            "open",
            sha2,
            Some(&item_id),
        );
        let id4 = flow
            .ingest(WS, None, make_ev("e4", sha1))
            .await
            .unwrap()
            .id()
            .unwrap()
            .to_string();
        let row4 = wait_signal_settled(&env, &flow, &id4).await;
        assert_eq!(row4.outcome, "ignored");
        assert_eq!(row4.reason, "head_superseded");
        assert_eq!(fake.candidates().len(), 1);

        // 5) Failure on the NEW head sha2 -> opens a fresh proposal.
        let id5 = flow
            .ingest(WS, None, make_ev("e5", sha2))
            .await
            .unwrap()
            .id()
            .unwrap()
            .to_string();
        let row5 = wait_signal_settled(&env, &flow, &id5).await;
        assert_eq!(row5.outcome, "item");
        assert_eq!(row5.reason, "item_closed_proposed");
        assert!(row5.decision.is_some());
        assert_ne!(row5.decision, Some(decision1));
        assert_eq!(fake.candidates().len(), 2);

        // 6) Merged PR -> ignored with `pr_merged`.
        seed_pr_row(
            env.store(),
            "ghp_1",
            "ghr_1",
            42,
            "merged",
            sha2,
            Some(&item_id),
        );
        let id6 = flow
            .ingest(WS, None, make_ev("e6", sha2))
            .await
            .unwrap()
            .id()
            .unwrap()
            .to_string();
        let row6 = wait_signal_settled(&env, &flow, &id6).await;
        assert_eq!(row6.outcome, "ignored");
        assert_eq!(row6.reason, "pr_merged");
        assert_eq!(fake.candidates().len(), 2);

        // 7) Closed (unmerged) PR -> ignored with `pr_closed`.
        seed_pr_row(
            env.store(),
            "ghp_1",
            "ghr_1",
            42,
            "closed",
            sha2,
            Some(&item_id),
        );
        let id7 = flow
            .ingest(WS, None, make_ev("e7", sha2))
            .await
            .unwrap()
            .id()
            .unwrap()
            .to_string();
        let row7 = wait_signal_settled(&env, &flow, &id7).await;
        assert_eq!(row7.outcome, "ignored");
        assert_eq!(row7.reason, "pr_closed");
        assert_eq!(fake.candidates().len(), 2);
    }

    #[test]
    fn flow_i18n_keys_render_without_han_in_english() {
        let en = steve_i18n::with(steve_i18n::EN, || {
            vec![
                steve_i18n::t!("github.flow.pr_merged_ignored", number = 42),
                steve_i18n::t!("github.flow.pr_closed_ignored", number = 42),
                steve_i18n::t!("github.flow.pr_missing_ignored", number = 42),
                steve_i18n::t!("github.flow.pr_missing_no_number_ignored"),
                steve_i18n::t!("github.flow.pr_head_superseded", number = 42),
                steve_i18n::t!("github.flow.item_closed_ignored", item = "ST-1"),
                steve_i18n::t!(
                    "github.flow.item_closed_proposed",
                    item = "ST-1",
                    proposal = "ST-2"
                ),
                steve_i18n::t!(
                    "github.flow.item_closed_linked_proposal",
                    item = "ST-1",
                    proposal = "ST-2"
                ),
                steve_i18n::t!(
                    "github.flow.item_closed_proposal_handled",
                    item = "ST-1",
                    proposal = "ST-2"
                ),
                steve_i18n::t!(
                    "github.flow.closed_pr_proposal_title",
                    number = 42,
                    item = "ST-1"
                ),
                steve_i18n::t!("github.flow.closed_item_proposal_title", item = "ST-1"),
            ]
        });
        assert!(
            en.iter()
                .all(|t| !t.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c))),
            "{en:?}"
        );
    }

    /// Wraps `FakeCore`, inserting a delay inside `create_item` so concurrent `github.check_failed`
    /// runs overlap before any proposal is committed.
    struct SlowCreateCore {
        inner: Arc<FakeCore>,
        delay: Duration,
    }

    #[async_trait]
    impl steve_flow::Core for SlowCreateCore {
        async fn create_item(&self, req: steve_flow::ItemRequest) -> Result<String, String> {
            tokio::time::sleep(self.delay).await;
            self.inner.create_item(req).await
        }
        async fn submit_item_candidate(
            &self,
            req: steve_flow::ports::ItemCandidateRequest,
        ) -> Result<steve_types::IntakeOutcome, String> {
            tokio::time::sleep(self.delay).await;
            self.inner.submit_item_candidate(req).await
        }
        async fn pause_item(&self, ws: &str, item_id: &str) -> Result<(), String> {
            self.inner.pause_item(ws, item_id).await
        }
        async fn resume_item(&self, ws: &str, item_id: &str) -> Result<(), String> {
            self.inner.resume_item(ws, item_id).await
        }
        async fn digest_text(&self, ws: &str) -> Result<String, String> {
            self.inner.digest_text(ws).await
        }
        async fn supplement(
            &self,
            ws: &str,
            item_id: &str,
            text: &str,
            mode: &str,
        ) -> Result<(), SupplementError> {
            self.inner.supplement(ws, item_id, text, mode).await
        }
        async fn start_scope_session(
            &self,
            req: steve_flow::ScopeSessionRequest,
        ) -> Result<String, steve_flow::ScopeSessionError> {
            self.inner.start_scope_session(req).await
        }
        async fn send_scope_session_message(
            &self,
            ws: &str,
            session_id: &str,
            text: &str,
            actor: &str,
        ) -> Result<(), steve_flow::ScopeSessionError> {
            self.inner
                .send_scope_session_message(ws, session_id, text, actor)
                .await
        }
        async fn end_scope_session(
            &self,
            ws: &str,
            session_id: &str,
        ) -> Result<(), steve_flow::ScopeSessionError> {
            self.inner.end_scope_session(ws, session_id).await
        }
        async fn spawn_scope_item_task(
            &self,
            req: steve_flow::SpawnScopeItemTask,
        ) -> Result<steve_flow::ScopeTaskCreated, steve_types::ScopeTaskError> {
            self.inner.spawn_scope_item_task(req).await
        }
        async fn drop_item(
            &self,
            ws: &str,
            item_id: &str,
            actor: &str,
        ) -> Result<(), steve_types::ScopeTaskError> {
            self.inner.drop_item(ws, item_id, actor).await
        }
        async fn route_scope_turn(
            &self,
            req: steve_flow::ScopeRouteRequest,
        ) -> Result<steve_flow::ScopeRouteOutcome, steve_flow::ScopeRouteError> {
            self.inner.route_scope_turn(req).await
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_same_head_check_failed_creates_only_one_proposal() {
        let fake = Arc::new(FakeCore::default());
        let slow = Arc::new(SlowCreateCore {
            inner: fake.clone(),
            delay: Duration::from_millis(150),
        });
        let setup = FlowSetup::new(slow)
            .item_finder(BY, Arc::new(GhPrFinder))
            .action(Arc::new(GhItemLink));
        let env = TestEnv::new(|r| setup.register(r));
        *fake.store.lock().expect("lock") = Some(env.store().clone());
        steve_store::testkit::flow::seed_workspace(env.store()).expect("seed");
        let flow = setup.build(env.modules.clone(), Arc::new(GraphEngine));

        let item_id = steve_store::testkit::flow::create_item(
            env.store(),
            steve_store::testkit::flow::FixtureItem {
                ws: WS,
                title: "Ended delivery",
                bot: "steve",
                project: Some("prj_a"),
                source: ("GitHub", steve_types::ItemSourceKind::Sig),
                requester: None,
                tag_ids: &[],
                propose: false,
                accept_auto: false,
            },
        )
        .expect("seed item");
        steve_store::testkit::flow::set_item_phase(env.store(), &item_id, ItemPhase::Closed)
            .expect("close item");

        let graph = steve_flow::graph::validate(&template_graph(), &flow.nodes).expect("graph");
        env.store()
            .write::<_, ApiError>(|tx| {
                flows::create(
                    tx,
                    WS,
                    "steve",
                    &NewFlow {
                        kind: "flow",
                        name: TEMPLATE_NAME,
                        description: "test",
                        graph: &graph,
                        origin: TEMPLATE_ORIGIN,
                        origin_label: "template",
                        enabled: true,
                    },
                    env.clock.now(),
                )?;
                Ok(())
            })
            .expect("create flow");

        let sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        seed_pr_row(
            env.store(),
            "ghp_conc",
            "ghr_1",
            77,
            "open",
            sha,
            Some(&item_id),
        );

        let make_ev = |ext: &str, job: &str| {
            let mut ev = RawEvent::new(
                "github",
                "github.check_failed",
                ext,
                env.clock.now(),
                format!("acme/demo · PR #77 检查失败：{job}"),
            );
            ev.thread_key = Some("pr:ghp_conc".into());
            ev.group_key = Some("repo:ghr_1".into());
            ev.payload = json!({
                "repo": "acme/demo",
                "number": 77,
                "title": "PR #77",
                "url": "https://github.com/acme/demo/pull/77",
                "head_ref": "feat/demo",
                "head_sha": sha,
                "item_id": item_id,
                "failed": [{"name": job, "job_id": 1, "url": ""}],
                "ci_fail": "supplement",
            });
            ev
        };

        let (ing1, ing2) = tokio::join!(
            flow.ingest(WS, None, make_ev("conc:job-a", "job-a")),
            flow.ingest(WS, None, make_ev("conc:job-b", "job-b")),
        );
        let id1 = ing1.unwrap().id().unwrap().to_string();
        let id2 = ing2.unwrap().id().unwrap().to_string();
        let (row1, row2) = tokio::join!(
            wait_signal_settled(&env, &flow, &id1),
            wait_signal_settled(&env, &flow, &id2),
        );

        assert_eq!(
            fake.candidates().len(),
            1,
            "concurrent same-head check_failed runs must create exactly one proposal"
        );
        assert!(fake.created().is_empty());
        let mut pairs = vec![
            (
                row1.outcome.as_str(),
                row1.reason.as_str(),
                row1.decision.clone(),
            ),
            (
                row2.outcome.as_str(),
                row2.reason.as_str(),
                row2.decision.clone(),
            ),
        ];
        pairs.sort_by_key(|(o, _, _)| *o);
        assert_eq!(pairs[0].0, "item", "{pairs:?}");
        assert_eq!(pairs[0].1, "item_closed_proposed", "{pairs:?}");
        assert_eq!(pairs[1].0, "linked", "{pairs:?}");
        assert_eq!(pairs[1].1, "item_closed_existing_proposal", "{pairs:?}");
        assert!(pairs[0].2.is_some());
        assert_eq!(pairs[0].2, pairs[1].2);
    }

    #[tokio::test]
    async fn followed_pr_works_in_mcp_and_panel_and_orphan_claim_recovers() {
        let fake = Arc::new(FakeCore::default());
        fake.set_direct_intake(true);
        let setup = FlowSetup::new(fake.clone())
            .item_finder(BY, Arc::new(GhPrFinder))
            .action(Arc::new(GhItemLink));
        let env = TestEnv::new(|r| setup.register(r));
        *fake.store.lock().expect("lock") = Some(env.store().clone());
        steve_store::testkit::flow::seed_workspace(env.store()).expect("seed");
        let flow = setup.build(env.modules.clone(), Arc::new(GraphEngine));

        let item_id = steve_store::testkit::flow::create_item(
            env.store(),
            steve_store::testkit::flow::FixtureItem {
                ws: WS,
                title: "Ended delivery",
                bot: "steve",
                project: Some("prj_a"),
                source: ("GitHub", steve_types::ItemSourceKind::Sig),
                requester: None,
                tag_ids: &[],
                propose: false,
                accept_auto: false,
            },
        )
        .expect("seed item");
        steve_store::testkit::flow::set_item_phase(env.store(), &item_id, ItemPhase::Closed)
            .expect("close item");

        let graph = steve_flow::graph::validate(&template_graph(), &flow.nodes).expect("graph");
        env.store()
            .write::<_, ApiError>(|tx| {
                flows::create(
                    tx,
                    WS,
                    "steve",
                    &NewFlow {
                        kind: "flow",
                        name: TEMPLATE_NAME,
                        description: "test",
                        graph: &graph,
                        origin: TEMPLATE_ORIGIN,
                        origin_label: "template",
                        enabled: true,
                    },
                    env.clock.now(),
                )?;
                Ok(())
            })
            .expect("create flow");

        let sha = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        seed_pr_row(
            env.store(),
            "ghp_mcp",
            "ghr_1",
            88,
            "open",
            sha,
            Some(&item_id),
        );
        env.store()
            .write::<_, steve_store::StoreError>(|tx| {
                steve_store::github::upsert_check(
                    tx,
                    &steve_store::github::CheckRow {
                        repo_id: "ghr_1".into(),
                        workspace_id: WS.into(),
                        head_sha: sha.into(),
                        kind: "check_run".into(),
                        ext_id: "501".into(),
                        name: "ci-gate".into(),
                        status: "completed".into(),
                        conclusion: Some("failure".into()),
                        url: "https://ci.example/501".into(),
                        run_id: None,
                        job_id: None,
                        summary: String::new(),
                        started: None,
                        completed: Some(1_700_000_000_000),
                        updated: 1_700_000_000_000,
                    },
                )
            })
            .expect("seed check");

        // Pre-seed an orphan claim pointing to a non-existent/deleted item to verify recovery.
        let dedupe_key = closed_pr_ci_dedupe_key(&item_id, Some("ghp_mcp"), Some(88), Some(sha));
        env.store()
            .write::<_, steve_store::StoreError>(|tx| {
                let key = claim_link_key(&dedupe_key);
                let mut orphan =
                    NewLink::new(key.subject, CLOSED_PR_CI_PREDICATE, key.object, "github");
                orphan.props = claim_props_value(&ClosedPrCiClaim::Proposed {
                    proposal_id: "ST-999999".into(),
                });
                links::Links(tx).add(WS, &orphan)?;
                Ok(())
            })
            .expect("seed orphan");

        let mut ev = RawEvent::new(
            "github",
            "github.check_failed",
            "mcp:e1",
            env.clock.now(),
            "acme/demo · PR #88 检查失败：ci-gate",
        );
        ev.thread_key = Some("pr:ghp_mcp".into());
        ev.group_key = Some("repo:ghr_1".into());
        ev.payload = json!({
            "repo": "acme/demo",
            "number": 88,
            "title": "PR #88",
            "url": "https://github.com/acme/demo/pull/88",
            "head_ref": "feat/demo",
            "head_sha": sha,
            "item_id": item_id,
            "failed": [{"name": "ci-gate", "job_id": null, "url": "https://ci.example/501"}],
            "ci_fail": "supplement",
        });
        let id1 = flow
            .ingest(WS, None, ev)
            .await
            .unwrap()
            .id()
            .unwrap()
            .to_string();
        let row1 = wait_signal_settled(&env, &flow, &id1).await;
        assert_eq!(row1.outcome, "item");
        assert_eq!(row1.reason, "item_closed_proposed");
        let proposal_id = row1.item.expect("proposal id");
        assert_ne!(proposal_id, "ST-999999");

        // Panel on the follow-up proposal item must display PR #88.
        let panels = env
            .store()
            .read(|r| crate::panel::item_panels(r, WS, &proposal_id, env.clock.now()))
            .expect("panels");
        assert_eq!(panels.len(), 1, "{panels:?}");
        assert_eq!(panels[0].id, "github.pr:ghp_mcp");

        // GitHub MCP tools (`steve_github_status` + `steve_github_ci_log`) on the follow-up
        // proposal item must resolve PR #88 and its failing check.
        let keys = tempfile::tempdir().expect("keys");
        let vault = steve_modules::vault::Vault::new(
            env.store().clone(),
            Arc::new(steve_modules::vault::keystore::FileKeyStore::open(keys.path()).unwrap()),
        );
        let cfg = steve_modules::accounts::connections::ConnectionsConfig::new(
            vec!["http://hub.test:8440".into()],
            true,
            |_| None,
        );
        let mut b = steve_modules::accounts::connections::Connections::builder(
            env.modules.clone(),
            vault,
            cfg,
        );
        for p in crate::providers() {
            b = b.provider(p);
        }
        let gh = GitHub::new(
            b.build(),
            crate::GitHubEnv::default(),
            Arc::new(steve_runtime::cache::Caches::new(Default::default())),
        );
        let cx = steve_modules::contacts::mcp::McpCx {
            ws: WS.into(),
            user: "usr_dev".into(),
            bot_id: "steve".into(),
            item_id: Some(proposal_id.clone()),
            session_id: None,
            ..Default::default()
        };
        let status_out = crate::mcp::call(&gh, &cx, crate::mcp::STATUS, &json!({}))
            .await
            .expect("steve_github_status on follow-up proposal");
        assert!(
            status_out.text.contains("#88") && status_out.text.contains("ci-gate"),
            "{}",
            status_out.text
        );
        let log_out = crate::mcp::call(&gh, &cx, crate::mcp::CI_LOG, &json!({"job": "ci-gate"}))
            .await
            .expect("steve_github_ci_log on follow-up proposal");
        assert!(
            log_out.text.contains("https://ci.example/501"),
            "{}",
            log_out.text
        );
    }

    #[tokio::test]
    async fn missing_explicit_pr_fails_closed_missing_sha_dedupes_and_pr_number_renders() {
        let fake = Arc::new(FakeCore::default());
        let setup = FlowSetup::new(fake.clone())
            .item_finder(BY, Arc::new(GhPrFinder))
            .action(Arc::new(GhItemLink));
        let env = TestEnv::new(|r| setup.register(r));
        *fake.store.lock().expect("lock") = Some(env.store().clone());
        steve_store::testkit::flow::seed_workspace(env.store()).expect("seed");
        let flow = setup.build(env.modules.clone(), Arc::new(GraphEngine));

        let item_id = steve_store::testkit::flow::create_item(
            env.store(),
            steve_store::testkit::flow::FixtureItem {
                ws: WS,
                title: "Ended delivery",
                bot: "steve",
                project: Some("prj_a"),
                source: ("GitHub", steve_types::ItemSourceKind::Sig),
                requester: None,
                tag_ids: &[],
                propose: false,
                accept_auto: false,
            },
        )
        .expect("seed item");
        steve_store::testkit::flow::set_item_phase(env.store(), &item_id, ItemPhase::Closed)
            .expect("close item");

        let graph = steve_flow::graph::validate(&template_graph(), &flow.nodes).expect("graph");
        env.store()
            .write::<_, ApiError>(|tx| {
                flows::create(
                    tx,
                    WS,
                    "steve",
                    &NewFlow {
                        kind: "flow",
                        name: TEMPLATE_NAME,
                        description: "test",
                        graph: &graph,
                        origin: TEMPLATE_ORIGIN,
                        origin_label: "template",
                        enabled: true,
                    },
                    env.clock.now(),
                )?;
                Ok(())
            })
            .expect("create flow");

        // 1) Explicit `pr:<missing_id>` must fail closed as `ignored / pr_missing`.
        let mut missing_ev = RawEvent::new(
            "github",
            "github.check_failed",
            "missing:1",
            env.clock.now(),
            "acme/demo · PR #99 检查失败：ci-gate",
        );
        missing_ev.thread_key = Some("pr:ghp_deleted".into());
        missing_ev.group_key = Some("repo:ghr_deleted".into());
        missing_ev.payload = json!({
            "repo": "acme/demo",
            "number": 99,
            "head_sha": "cccccccccccccccccccccccccccccccccccccccc",
            "item_id": item_id,
            "failed": [{"name": "ci-gate", "job_id": 1, "url": ""}],
            "ci_fail": "supplement",
        });
        let id_missing = flow
            .ingest(WS, None, missing_ev)
            .await
            .unwrap()
            .id()
            .unwrap()
            .to_string();
        let row_missing = wait_signal_settled(&env, &flow, &id_missing).await;
        assert_eq!(row_missing.outcome, "ignored");
        assert_eq!(row_missing.reason, "pr_missing");
        assert!(fake.created().is_empty());

        // 2) PR exists in store with number 42, but event omits both `payload.number` and `head_sha`:
        //    - proposal title and goal must both render `#42` (not empty `PR #`) and reference
        //      `steve_github_read`;
        //    - a second failure without `head_sha` must still deduplicate to the same proposal.
        seed_pr_row(
            env.store(),
            "ghp_nosha",
            "ghr_1",
            42,
            "open",
            "",
            Some(&item_id),
        );
        let make_nosha = |ext: &str| {
            let mut ev = RawEvent::new(
                "github",
                "github.check_failed",
                ext,
                env.clock.now(),
                "acme/demo · PR #42 检查失败：ci-gate",
            );
            ev.thread_key = Some("pr:ghp_nosha".into());
            ev.group_key = Some("repo:ghr_1".into());
            ev.payload = json!({
                "repo": "acme/demo",
                "item_id": item_id,
                "failed": [{"name": "ci-gate", "job_id": 1, "url": ""}],
                "ci_fail": "supplement",
            });
            ev
        };
        let id_a = flow
            .ingest(WS, None, make_nosha("nosha:1"))
            .await
            .unwrap()
            .id()
            .unwrap()
            .to_string();
        let row_a = wait_signal_settled(&env, &flow, &id_a).await;
        assert_eq!(row_a.outcome, "item");
        assert_eq!(row_a.reason, "item_closed_proposed");
        let created = fake.candidates();
        assert!(fake.created().is_empty());
        assert_eq!(created.len(), 1);
        assert!(created[0].title.contains("#42"), "{}", created[0].title);
        assert!(created[0].goal.contains("PR #42"), "{}", created[0].goal);
        assert!(
            created[0].goal.contains("steve_github_read"),
            "{}",
            created[0].goal
        );

        let id_b = flow
            .ingest(WS, None, make_nosha("nosha:2"))
            .await
            .unwrap()
            .id()
            .unwrap()
            .to_string();
        let row_b = wait_signal_settled(&env, &flow, &id_b).await;
        assert_eq!(row_b.outcome, "linked");
        assert_eq!(row_b.reason, "item_closed_existing_proposal");
        assert_eq!(row_b.decision, row_a.decision);
        assert_eq!(fake.candidates().len(), 1);
    }

    #[tokio::test]
    async fn default_branch_check_failed_template_produces_structured_branch_proposal() {
        use steve_modules::outbound::{UNTRUSTED_CLOSE, UNTRUSTED_OPEN};
        use steve_types::{
            CiFailedCheck, CiFailureCategory, CiFailureProposalData, CiFailureTarget,
            CiSuggestedAction, DecisionPrompt,
        };

        let fake = Arc::new(FakeCore::default());
        let setup = FlowSetup::new(fake.clone())
            .item_finder(BY, Arc::new(GhPrFinder))
            .action(Arc::new(GhItemLink));
        let env = TestEnv::new(|r| setup.register(r));
        *fake.store.lock().expect("lock") = Some(env.store().clone());
        steve_store::testkit::flow::seed_workspace(env.store()).expect("seed");
        let flow = setup.build(env.modules.clone(), Arc::new(GraphEngine));

        let graph = steve_flow::graph::validate(&template_graph(), &flow.nodes).expect("graph");
        env.store()
            .write::<_, ApiError>(|tx| {
                flows::create(
                    tx,
                    WS,
                    "steve",
                    &NewFlow {
                        kind: "flow",
                        name: TEMPLATE_NAME,
                        description: "test",
                        graph: &graph,
                        origin: TEMPLATE_ORIGIN,
                        origin_label: "template",
                        enabled: true,
                    },
                    env.clock.now(),
                )?;
                Ok(())
            })
            .expect("create flow");

        let mut ev = RawEvent::new(
            "github",
            "github.check_failed",
            "checks:ghr_1:main:deadbeef:failure:cr_1",
            env.clock.now(),
            "acme/demo · main 检查失败：rust-test (ubuntu-22.04, 1/4)",
        );
        ev.thread_key = Some("branch:ghr_1:main".into());
        ev.group_key = Some("repo:ghr_1".into());
        ev.scope_ext_id = Some("acme/demo".into());
        ev.payload = json!({
            "repo": "acme/demo",
            "number": null,
            "title": null,
            "url": "https://github.com/acme/demo/commit/deadbeef01234567",
            "head_ref": "main",
            "head_sha": "deadbeef01234567",
            "item_id": null,
            "failed": [{
                "name": "rust-test (ubuntu-22.04, 1/4)",
                "conclusion": "failure",
                "job_id": 42,
                "url": "https://github.com/acme/demo/actions/runs/1/job/42"
            }]
        });

        let sig_id = flow
            .ingest(WS, None, ev)
            .await
            .unwrap()
            .id()
            .unwrap()
            .to_string();
        let row = wait_signal_settled(&env, &flow, &sig_id).await;
        assert_eq!(row.outcome, "item");
        let dec_id = row.decision.expect("decision id");

        assert!(fake.created().is_empty());
        let candidates = fake.candidates();
        assert_eq!(candidates.len(), 1, "{candidates:?}");
        let req = &candidates[0];
        assert!(req.goal.contains(UNTRUSTED_OPEN), "{}", req.goal);
        assert!(req.goal.contains(UNTRUSTED_CLOSE), "{}", req.goal);
        assert_eq!(
            req.ci_failure,
            Some(CiFailureProposalData {
                repo: "acme/demo".into(),
                target: CiFailureTarget::Branch {
                    name: "main".into(),
                },
                head_sha: Some("deadbeef01234567".into()),
                url: Some("https://github.com/acme/demo/commit/deadbeef01234567".into()),
                failed: vec![CiFailedCheck {
                    name: "rust-test (ubuntu-22.04, 1/4)".into(),
                    conclusion: Some("failure".into()),
                    url: Some("https://github.com/acme/demo/actions/runs/1/job/42".into()),
                }],
                category: CiFailureCategory::CodeFailure,
                suggested_action: CiSuggestedAction::FixCode,
                configured_goal: None,
            })
        );
        assert!(!req.summary.contains(UNTRUSTED_OPEN), "{}", req.summary);
        assert!(!req.summary.contains(UNTRUSTED_CLOSE), "{}", req.summary);
        let parsed: Value = serde_json::from_str(&req.summary).expect("pretty JSON detail");
        assert_eq!(parsed["head_ref"], "main");
        assert!(parsed["number"].is_null(), "{parsed}");

        let dec = env.store().decisions().get(&dec_id).unwrap().unwrap();
        assert_eq!(dec.subject_type, steve_types::ITEM_PROPOSAL_SUBJECT_TYPE);
        assert!(dec.item_id.is_none());
        match dec.question_template {
            Some(DecisionPrompt::ItemProposal(p)) => {
                assert_eq!(p.ci_failure, req.ci_failure);
            }
            other => panic!("expected ItemProposal prompt, got {other:?}"),
        }
    }
}
