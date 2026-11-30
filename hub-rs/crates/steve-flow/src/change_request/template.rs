//! Plugin-installable platform-neutral flow graph for automated review, rework, and merge.

use serde_json::{Value, json};

use super::events::{CHECKS_PASSED, REVIEW_WAIT_TIMEOUT, SOURCE};

/// Builds the platform-neutral `steve-flow` DAG installed by hosting platform plugins (and
/// visible/toggleable/editable on `#/auto/rules`).
pub fn review_merge_graph() -> Value {
    json!({
        "nodes": [
            {
                "id": "t",
                "kind": "trigger",
                "title": "CI 检查通过",
                "config": {
                    "source": SOURCE,
                    "types": [CHECKS_PASSED]
                }
            },
            {
                "id": "admit",
                "kind": "action",
                "title": "检查准入与认领 head",
                "config": {
                    "action": "change_request.admit"
                }
            },
            {
                "id": "admit_sw",
                "kind": "filter",
                "title": "分流准入结果",
                "config": {
                    "rules": [
                        { "label": "proceed", "when": "steps.admit.decision == \"proceed\"" },
                        { "label": "escalate", "when": "steps.admit.decision == \"escalate\"" }
                    ],
                    "else_label": "skip"
                }
            },
            {
                "id": "skip_end",
                "kind": "action",
                "title": "跳过",
                "config": {
                    "action": "ignore",
                    "reason": "未达到自动评审条件或当前 head 已处理"
                }
            },
            {
                "id": "start_rev",
                "kind": "action",
                "title": "派发独立评审",
                "config": {
                    "action": "change_request.start_review"
                }
            },
            {
                "id": "wait_rev",
                "kind": "wait",
                "title": "等待评审结果",
                "config": {
                    "mode": "event",
                    "match": {
                        "source": "item",
                        "type": ["item.done", "item.dropped"],
                        "when": "event.payload.item_id == steps.start_rev.review_item_id"
                    },
                    "timeout": REVIEW_WAIT_TIMEOUT,
                    "timeout_label": "timeout"
                }
            },
            {
                "id": "collect",
                "kind": "action",
                "title": "汇总评审结论并评论",
                "config": {
                    "action": "change_request.collect_verdict"
                }
            },
            {
                "id": "verdict_sw",
                "kind": "filter",
                "title": "分流评审结论",
                "config": {
                    "rules": [
                        { "label": "approve_merge", "when": "steps.collect.decision == \"approve_merge\"" },
                        { "label": "rework", "when": "steps.collect.decision == \"rework\"" },
                        { "label": "escalate", "when": "steps.collect.decision == \"escalate\"" }
                    ],
                    "else_label": "done"
                }
            },
            {
                "id": "merge",
                "kind": "action",
                "title": "门禁复核并合并",
                "config": {
                    "action": "change_request.merge"
                }
            },
            {
                "id": "merge_sw",
                "kind": "filter",
                "title": "分流合并结果",
                "config": {
                    "rules": [
                        { "label": "rework", "when": "steps.merge.outcome == \"rework\"" },
                        { "label": "escalate", "when": "steps.merge.outcome == \"escalate\"" }
                    ],
                    "else_label": "done"
                }
            },
            {
                "id": "rework",
                "kind": "action",
                "title": "下发返工轮次",
                "config": {
                    "action": "change_request.rework"
                }
            },
            {
                "id": "escalate",
                "kind": "action",
                "title": "升级给主人确认",
                "config": {
                    "action": "change_request.escalate"
                }
            },
            {
                "id": "done_end",
                "kind": "action",
                "title": "结束",
                "config": {
                    "action": "ignore",
                    "reason": "流程完成"
                }
            }
        ],
        "edges": [
            { "from": "t", "to": "admit", "label": "" },
            { "from": "admit", "to": "admit_sw", "label": "" },
            { "from": "admit_sw", "to": "start_rev", "label": "proceed" },
            { "from": "admit_sw", "to": "escalate", "label": "escalate" },
            { "from": "admit_sw", "to": "skip_end", "label": "skip" },
            { "from": "start_rev", "to": "wait_rev", "label": "" },
            { "from": "wait_rev", "to": "collect", "label": "" },
            { "from": "wait_rev", "to": "escalate", "label": "timeout" },
            { "from": "collect", "to": "verdict_sw", "label": "" },
            { "from": "verdict_sw", "to": "merge", "label": "approve_merge" },
            { "from": "verdict_sw", "to": "rework", "label": "rework" },
            { "from": "verdict_sw", "to": "escalate", "label": "escalate" },
            { "from": "verdict_sw", "to": "done_end", "label": "done" },
            { "from": "merge", "to": "merge_sw", "label": "" },
            { "from": "merge_sw", "to": "rework", "label": "rework" },
            { "from": "merge_sw", "to": "escalate", "label": "escalate" },
            { "from": "merge_sw", "to": "done_end", "label": "done" }
        ]
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::{branch_warnings, validate};
    use crate::nodes::NodeRegistry;
    use crate::nodes::action::Actions;

    #[test]
    fn default_review_merge_graph_validates_cleanly_with_no_branch_warnings() {
        let reg = NodeRegistry::builtin(Actions::default());
        let g = validate(&review_merge_graph(), &reg).expect("graph should validate");
        let warnings = branch_warnings(&g);
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
    }
}
