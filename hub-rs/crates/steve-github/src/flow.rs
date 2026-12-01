//! The seams to the flow module: signals into `steve_flow::ingest`, the `gh_pr`
//! lookup of `item.link`, and the “PR 检查失败” template installed when the first repo is linked.
//!
//! S2's `item.link` only accepts its built-in methods, so this module registers an `item.link`
//! that accepts `by:"gh_pr"` too and hands every other method to S2's own action unchanged
//! ([`GhItemLink`]). For `gh_pr` the supplement is the spec's fixed text, so the agent knows to use
//! `steve_github_ci_log` and to hand off the branch update to the owner.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};
use steve_flow::flows::{self, NewFlow};
use steve_flow::nodes::action::{ItemLink, item_create_event};
use steve_flow::nodes::{NodeOutcome, Rule, RunCx};
use steve_flow::{Action, ActorRef, FlowCx, FlowResult, ItemFinder, RawEvent, SupplementError};
use steve_modules::ApiError;
use steve_store::base::ObjRef;
use steve_store::base::links::{self, NewLink};
use steve_types::ItemPhase;

use crate::GitHub;
use crate::events::{EventSink, SignalEvent};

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
        raw.group_key = ev.group_key;
        raw.scope_ext_id = ev.scope_ext_id;
        raw.actor = ev.actor.map(|a| ActorRef::Handle {
            system: "github".into(),
            handle: a.login,
            display_name: None,
            signature_org: None,
        });
        raw.payload = ev.payload;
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
/// Link predicate deduplicating follow-up CI proposals for a closed item's `(pr_or_item, head_sha)`.
const CLOSED_PR_CI_PREDICATE: &str = "gh_closed_pr_ci";
/// Provenance predicate linking a follow-up CI proposal back to the ended item whose PR failed.
const FOLLOWS_PREDICATE: &str = "follows";
/// Counter metric recording GitHub PR link outcomes at the flow boundary.
const PR_LINK_METRIC: &str = "steve_github_pr_link_total";

/// Live state of the pull request referenced by a `github.check_failed` signal.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PrTargetState {
    Merged {
        number: i64,
    },
    Closed {
        number: i64,
    },
    HeadSuperseded {
        number: i64,
    },
    Live {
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

fn resolve_pr_target_state(
    store: &steve_store::Store,
    ws: &str,
    ev: &Value,
) -> FlowResult<PrTargetState> {
    let event_head = non_empty_str(&ev["payload"]["head_sha"]);
    let event_number = ev["payload"]["number"].as_i64();
    let pr = store.read::<_, steve_store::StoreError>(|r| {
        if let Some(pr_id) = ev["thread_key"]
            .as_str()
            .and_then(|k| k.strip_prefix("pr:"))
            .filter(|id| !id.is_empty())
            && let Some(pr) = steve_store::github::pr_get(r, pr_id)?
            && pr.workspace_id == ws
        {
            return Ok(Some(pr));
        }
        if let (Some(repo_id), Some(number)) = (
            ev["group_key"]
                .as_str()
                .and_then(|k| k.strip_prefix("repo:"))
                .filter(|id| !id.is_empty()),
            event_number,
        ) && let Some(pr) = steve_store::github::pr_by_number(r, repo_id, number)?
            && pr.workspace_id == ws
        {
            return Ok(Some(pr));
        }
        Ok(None)
    })?;
    Ok(match pr {
        Some(pr) if pr.state == "merged" => PrTargetState::Merged { number: pr.number },
        Some(pr) if pr.state != "open" => PrTargetState::Closed { number: pr.number },
        Some(pr)
            if event_head
                .as_deref()
                .is_some_and(|head| !pr.head_sha.is_empty() && pr.head_sha != head) =>
        {
            PrTargetState::HeadSuperseded { number: pr.number }
        }
        Some(pr) => PrTargetState::Live {
            pr_id: Some(pr.id),
            number: Some(pr.number),
            head_sha: event_head.or_else(|| (!pr.head_sha.is_empty()).then_some(pr.head_sha)),
        },
        None => PrTargetState::Live {
            pr_id: None,
            number: event_number,
            head_sha: event_head,
        },
    })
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

fn closed_item_proposal_cfg(item: &str, project: Option<&str>, number: Option<i64>) -> Value {
    let title = match number {
        Some(n) => steve_i18n::t!(
            "github.flow.closed_pr_proposal_title",
            number = n,
            item = item
        ),
        None => steve_i18n::t!("github.flow.closed_item_proposal_title", item = item),
    };
    // Keep external GitHub fields inside `{{...}}` placeholders so `item_create_event` quotes
    // them as untrusted data while keeping trusted item references clear.
    let goal = if number.is_some() {
        format!(
            "原事项 {item} 已结束，但关联 PR #{{{{event.payload.number}}}}（{{{{event.payload.repo}}}}，提交 {{{{event.payload.head_sha}}}}）检查失败：{{{{event.summary}}}}。用 steve_github_ci_log 读日志后修复，修完请主人更新同一 PR 分支。"
        )
    } else {
        format!(
            "原事项 {item} 已结束，但关联 PR 检查失败：{{{{event.summary}}}}。用 steve_github_ci_log 读日志后修复，修完请主人更新同一 PR 分支。"
        )
    };
    let mut cfg = json!({
        "action": "item.create",
        "mode": "propose",
        "title": title,
        "goal": goal,
    });
    if let Some(proj) = project.filter(|p| !p.trim().is_empty()) {
        cfg["project"] = json!(proj);
    }
    cfg
}

/// Handles a PR event whose linked item is already `Closed`.
///
/// Closed items represent an explicit owner decision and are never reopened silently:
/// - for `github.check_failed` on an open PR's current head, deduplicates by `(pr_or_item, head_sha)`
///   and creates a `propose` follow-up item (inheriting the ended item's project and linked via
///   `follows`), or links to the existing proposal if this commit was already proposed;
/// - for non-check events, records an explicit `ignored` outcome.
async fn handle_closed_item(
    cx: &mut RunCx<'_>,
    input: &Value,
    ws: &str,
    ev: &Value,
    item: &str,
    project: Option<&str>,
    live: Option<(Option<&str>, Option<i64>, Option<&str>)>,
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
    let (pr_id, number, head_sha) = live.unwrap_or((None, ev["payload"]["number"].as_i64(), None));
    let dedupe_key = match (pr_id, head_sha) {
        (Some(pid), Some(sha)) => Some(format!("{pid}:{sha}")),
        (None, Some(sha)) => Some(format!("{item}:{sha}")),
        _ => None,
    };
    if let Some(key) = dedupe_key.as_deref() {
        let existing = cx.flow.store().read::<_, steve_store::StoreError>(|r| {
            let Some(proposal_id) = steve_store::link_repo::subject_for_object(
                r,
                ws,
                "item",
                CLOSED_PR_CI_PREDICATE,
                "gh_pr_head",
                key,
            )?
            else {
                return Ok(None);
            };
            let brief = steve_store::item_repo::item_brief(r, ws, &proposal_id)?;
            Ok(brief.map(|(_, phase)| (proposal_id, phase)))
        });
        match existing {
            Ok(Some((proposal_id, phase))) => {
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
                return NodeOutcome::next(json!({
                    "found": true,
                    "item_closed": true,
                    "deduped": true,
                    "previous_item_id": item,
                    "item_id": proposal_id,
                }));
            }
            Ok(None) => {}
            Err(e) => {
                record_pr_link_outcome("failed");
                return NodeOutcome::Fail(e.to_string());
            }
        }
    }

    let cfg = closed_item_proposal_cfg(item, project, number);
    let created = item_create_event(cx, &cfg, input).await;
    match created {
        NodeOutcome::Next { .. } => {
            if let Some(proposal_id) = cx.effects.item_id.clone() {
                let ws_owned = ws.to_owned();
                let item_owned = item.to_owned();
                let proposal_owned = proposal_id.clone();
                let dedupe_owned = dedupe_key.clone();
                let link_res = cx.flow.store().write::<_, steve_store::StoreError>(|tx| {
                    links::Links(tx).add(
                        &ws_owned,
                        &NewLink::new(
                            ObjRef::new("item", &proposal_owned),
                            FOLLOWS_PREDICATE,
                            ObjRef::new("item", &item_owned),
                            "sig",
                        ),
                    )?;
                    if let Some(key) = dedupe_owned.as_deref() {
                        links::Links(tx).add(
                            &ws_owned,
                            &NewLink::new(
                                ObjRef::new("item", &proposal_owned),
                                CLOSED_PR_CI_PREDICATE,
                                ObjRef::new("gh_pr_head", key),
                                "github",
                            ),
                        )?;
                    }
                    Ok(())
                });
                if let Err(err) = link_res {
                    tracing::warn!(
                        item = %item,
                        proposal = %proposal_id,
                        "closed-item proposal links: {err}"
                    );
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
            } else {
                record_pr_link_outcome("failed");
                NodeOutcome::Fail(format!("原事项 {item} 已结束，提修复方案时未返回事项编号"))
            }
        }
        other => {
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
        let live_pr = if is_check_failed {
            let state = match resolve_pr_target_state(cx.flow.store(), &ws, &ev) {
                Ok(state) => state,
                Err(e) => {
                    record_pr_link_outcome("failed");
                    return NodeOutcome::Fail(e.to_string());
                }
            };
            match state {
                PrTargetState::Merged { number } => {
                    return ignored_pr_link(
                        cx,
                        "ignored_pr_merged",
                        "pr_merged",
                        steve_i18n::t!("github.flow.pr_merged_ignored", number = number),
                        ev["payload"]["item_id"].as_str(),
                    );
                }
                PrTargetState::Closed { number } => {
                    return ignored_pr_link(
                        cx,
                        "ignored_pr_closed",
                        "pr_closed",
                        steve_i18n::t!("github.flow.pr_closed_ignored", number = number),
                        ev["payload"]["item_id"].as_str(),
                    );
                }
                PrTargetState::HeadSuperseded { number } => {
                    return ignored_pr_link(
                        cx,
                        "ignored_head_superseded",
                        "head_superseded",
                        steve_i18n::t!("github.flow.pr_head_superseded", number = number),
                        ev["payload"]["item_id"].as_str(),
                    );
                }
                PrTargetState::Live {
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
        let live_refs = live_pr
            .as_ref()
            .map(|(pid, num, sha)| (pid.as_deref(), *num, sha.as_deref()));

        if item_meta
            .as_ref()
            .is_some_and(|row| row.phase == ItemPhase::Closed)
        {
            return handle_closed_item(cx, input, &ws, &ev, &item, project.as_deref(), live_refs)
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
                    live_refs,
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
             "config": {"action": "item.create", "mode": "propose", "title": "主干检查失败：{{event.summary}}"}}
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
             "config": {"action": "item.create", "mode": "propose", "title": "{{event.summary}}"}}
        ],
        "edges": [{"from": "t", "to": "c"}]
    })
}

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
        use crate::automation as auto;
        let checks = self.install_one(
            ws,
            actor,
            TEMPLATE_ORIGIN,
            TEMPLATE_NAME,
            "关联事项的 PR 检查失败时，把失败的检查送给事项去修；主干失败时提一个建议事项。",
            template_graph(),
        )?;
        let review = self.install_one(
            ws,
            actor,
            auto::PR_FLOW,
            "GitHub PR 评审",
            "在仓库启用评审后，由无工具 Bot 分析 PR 差异并保存内部事项。",
            auto::graph(auto::PR_TYPE, "评审提交差异"),
        )?;
        let issues = self.install_one(
            ws,
            actor,
            auto::ISSUE_FLOW,
            "GitHub Issue 初筛",
            "在仓库启用初筛后，由无工具 Bot 判断新 Issue 并保存内部事项。",
            auto::graph(auto::ISSUE_TYPE, "初筛新 Issue"),
        )?;
        Ok(checks.or(review).or(issues))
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
        async fn pause_item(&self, ws: &str, item_id: &str) -> Result<(), String> {
            self.0.pause_item(ws, item_id).await
        }
        async fn resume_item(&self, ws: &str, item_id: &str) -> Result<(), String> {
            self.0.resume_item(ws, item_id).await
        }
        async fn post_steve_message(
            &self,
            ws: &str,
            text: &str,
            meta: Value,
        ) -> Result<(), String> {
            self.0.post_steve_message(ws, text, meta).await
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
                source: &json!(["GitHub", "sig"]),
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
        let created = fake.created();
        assert_eq!(created.len(), 1);
        assert!(created[0].propose);
        assert_eq!(created[0].project.as_deref(), Some("prj_a"));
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
        flow: &FlowCx,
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
                source: &json!(["GitHub", "sig"]),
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

        // 1) Open PR on current head + closed item -> creates 1 proposal in same project + follows link.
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
        let proposal_id = row1.item.clone().expect("proposal id");
        assert_ne!(proposal_id, item_id);
        assert_eq!(fake.created().len(), 1);
        assert!(fake.created()[0].propose);
        assert_eq!(fake.created()[0].project.as_deref(), Some("prj_a"));
        assert!(
            fake.calls()
                .iter()
                .all(|c| !matches!(c, steve_flow::testkit::CoreCall::Supplement { .. }))
        );
        let follows = env
            .store()
            .read::<_, steve_store::StoreError>(|r| {
                steve_store::link_repo::subject_for_object(
                    r,
                    WS,
                    "item",
                    FOLLOWS_PREDICATE,
                    "item",
                    &item_id,
                )
            })
            .unwrap();
        assert_eq!(follows.as_deref(), Some(proposal_id.as_str()));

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
        assert_eq!(row2.item.as_deref(), Some(proposal_id.as_str()));
        assert_eq!(fake.created().len(), 1);

        // 3) Once that proposal is closed, another failure on the SAME head settles as `ignored`.
        steve_store::testkit::flow::set_item_phase(env.store(), &proposal_id, ItemPhase::Closed)
            .expect("close proposal");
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
        assert_eq!(fake.created().len(), 1);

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
        assert_eq!(fake.created().len(), 1);

        // 5) Failure on the NEW head sha2 -> creates a fresh proposal.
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
        assert_eq!(fake.created().len(), 2);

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
        assert_eq!(fake.created().len(), 2);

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
        assert_eq!(fake.created().len(), 2);
    }

    #[test]
    fn flow_i18n_keys_render_without_han_in_english() {
        let en = steve_i18n::with(steve_i18n::EN, || {
            vec![
                steve_i18n::t!("github.flow.pr_merged_ignored", number = 42),
                steve_i18n::t!("github.flow.pr_closed_ignored", number = 42),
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
}
