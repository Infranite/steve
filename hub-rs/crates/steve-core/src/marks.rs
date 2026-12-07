//! Statistics hooks: the structured points of an item's life that the
//! statistics read instead of timeline text. Status changes are recorded by the store itself; the
//! orchestrator only marks deliveries, fail cards, release outcomes and pull requests, one call each.
//!
//! A mark that cannot be written is logged and dropped: statistics never stop the work they describe.

use serde_json::{Map, Value, json};
use steve_store::NewMark;

/// Explicit failure reason codes recorded on `fail` marks (`restart | stall | error | release | other`).
pub mod fail_reason {
    /// Interrupted by a Hub or Node restart.
    pub const RESTART: &str = "restart";
    /// Agent stopped without delivering or asking.
    pub const STALL: &str = "stall";
    /// Session errored or failed to start.
    pub const ERROR: &str = "error";
    /// Release failed or did not start.
    pub const RELEASE: &str = "release";
    /// Any other failure cause.
    pub const OTHER: &str = "other";

    pub(crate) fn normalize(code: &str) -> &'static str {
        match code {
            RESTART => RESTART,
            STALL => STALL,
            ERROR => ERROR,
            RELEASE => RELEASE,
            _ => OTHER,
        }
    }
}

use crate::Tx;
use crate::release::NO_RESULT;

/// The `release` mark's value for an outcome written on the approved release decision; `None` for
/// `releasing` (not an outcome yet) and anything unknown. A failure that went back to the previous
/// version is `rolled_back`; one nobody reported (`NO_RESULT`) is `unknown`.
pub(crate) fn release_value(outcome: &str, result: &Map<String, Value>) -> Option<&'static str> {
    let text = |k: &str| result.get(k).and_then(Value::as_str).unwrap_or_default();
    match outcome.parse::<steve_types::ReleaseOutcome>().ok() {
        Some(steve_types::ReleaseOutcome::Released) => Some("released"),
        Some(steve_types::ReleaseOutcome::NotReleased) => Some("not_released"),
        Some(steve_types::ReleaseOutcome::Failed) if text("reason") == NO_RESULT => Some("unknown"),
        Some(steve_types::ReleaseOutcome::Failed) if text("note").starts_with("已回到") => {
            Some("rolled_back")
        }
        Some(steve_types::ReleaseOutcome::Failed) => Some("failed"),
        Some(steve_types::ReleaseOutcome::Releasing) | None => None,
    }
}

/// Why Steve refused a delivery: the reason code of its `reject` mark.
pub mod reject {
    /// Prerequisite items are unfinished or waiting to resume.
    pub const DEPENDENCY: &str = "dependency";
    /// The design confirmation needs a design file that opens and was received.
    pub const DESIGN_FILE: &str = "design_file";
    /// A check names a scope that does not exist.
    pub const SCOPE: &str = "scope";
    /// An active or unverified script workflow run blocks parent delivery.
    pub const WORKFLOW_OPEN: &str = "workflow_open";
}

impl Tx<'_> {
    fn stats_mark(&self, ws: &str, item_id: &str, m: NewMark) {
        let m = NewMark {
            workspace_id: ws.into(),
            item_id: item_id.into(),
            ts: crate::util::now(),
            ..m
        };
        if let Err(e) = self.db().store().stats().mark_add(&m) {
            tracing::warn!("stats mark {} {item_id}: {e}", m.kind);
        }
    }

    /// `deliver`: `auto` when the delivery was accepted by itself, else `manual` with the accept card.
    pub(crate) fn mark_deliver(
        &self,
        ws: &str,
        item_id: &str,
        actor: &str,
        decision: Option<&str>,
    ) {
        self.stats_mark(
            ws,
            item_id,
            NewMark {
                kind: "deliver".into(),
                to_v: Some(if decision.is_some() { "manual" } else { "auto" }.into()),
                actor: actor.into(),
                r#ref: decision.map(Into::into),
                ..Default::default()
            },
        );
    }

    /// `fail`: explicit failure `reason_code` (`fail_reason::*`), and the message in `detail.why`.
    pub(crate) fn mark_fail(
        &self,
        ws: &str,
        item_id: &str,
        reason_code: &str,
        why: &str,
        decision: &str,
    ) {
        self.stats_mark(
            ws,
            item_id,
            NewMark {
                kind: "fail".into(),
                to_v: Some(fail_reason::normalize(reason_code).into()),
                actor: "steve".into(),
                r#ref: Some(decision.into()),
                detail: json!({ "why": why }),
                ..Default::default()
            },
        );
    }

    /// `invalidate`: a closing was void; the reason code ([`crate::cycle::void`]), its text in `detail.why`.
    pub(crate) fn mark_invalidate(&self, ws: &str, item_id: &str, code: &str, why: &str) {
        self.stats_mark(
            ws,
            item_id,
            NewMark {
                kind: "invalidate".into(),
                to_v: Some(code.into()),
                actor: "steve".into(),
                detail: json!({ "why": why }),
                ..Default::default()
            },
        );
    }

    /// `reject`: Steve refused a delivery; the reason code ([`reject`]), the refusal in `detail.why`.
    pub(crate) fn mark_reject(&self, ws: &str, item_id: &str, actor: &str, code: &str, why: &str) {
        self.stats_mark(
            ws,
            item_id,
            NewMark {
                kind: "reject".into(),
                to_v: Some(code.into()),
                actor: actor.into(),
                detail: json!({ "why": why }),
                ..Default::default()
            },
        );
    }

    /// `release`: what became of an approved release, once it is known.
    pub(crate) fn mark_release(
        &self,
        item_id: &str,
        decision: &str,
        outcome: &str,
        result: &Map<String, Value>,
    ) {
        let Some(v) = release_value(outcome, result) else {
            return;
        };
        let Ok(Some(item)) = self.db().item(item_id) else {
            return;
        };
        let keep = |k: &str| result.get(k).cloned().unwrap_or(Value::Null);
        self.stats_mark(
            &item.workspace_id,
            item_id,
            NewMark {
                kind: "release".into(),
                to_v: Some(v.into()),
                actor: "steve".into(),
                r#ref: Some(decision.into()),
                detail: json!({ "version": keep("version"), "kind": keep("kind"), "reason": keep("reason") }),
                ..Default::default()
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obj(v: Value) -> Map<String, Value> {
        v.as_object().cloned().unwrap_or_default()
    }

    #[test]
    fn release_values() {
        use steve_store::views::decode_release_status;
        use steve_types::ReleaseOutcome;

        let none = Map::new();
        assert_eq!(release_value("released", &none), Some("released"));
        assert_eq!(release_value("not_released", &none), Some("not_released"));
        assert_eq!(release_value("releasing", &none), None);
        assert_eq!(
            release_value("failed", &obj(json!({"reason": "x", "note": "已回到 v1"}))),
            Some("rolled_back")
        );
        assert_eq!(
            release_value("failed", &obj(json!({"reason": NO_RESULT, "note": ""}))),
            Some("unknown")
        );
        assert_eq!(
            release_value(
                "failed",
                &obj(json!({"note": "Hub 已是新版本，前端仍是 v1"}))
            ),
            Some("failed")
        );

        // Parity between `steve_types::ReleaseOutcome` and `decode_release_status` / `release_value`.
        for outcome in [
            ReleaseOutcome::Releasing,
            ReleaseOutcome::Released,
            ReleaseOutcome::NotReleased,
            ReleaseOutcome::Failed,
        ] {
            let code = outcome.as_ref();
            let result = json!({ "approved": true, "outcome": code, "kind": "hub+web" });
            let decoded = decode_release_status("dec_1", "resolved", Some(&result))
                .expect("valid ReleaseOutcome decodes in ItemReleaseStatus");
            assert_eq!(decoded.outcome, outcome);
            let mark = release_value(code, &none);
            match outcome {
                ReleaseOutcome::Releasing => assert_eq!(mark, None),
                ReleaseOutcome::Released => assert_eq!(mark, Some("released")),
                ReleaseOutcome::NotReleased => assert_eq!(mark, Some("not_released")),
                ReleaseOutcome::Failed => assert_eq!(mark, Some("failed")),
            }
        }
        let unknown = json!({ "approved": true, "outcome": "unknown", "kind": "hub" });
        assert_eq!(
            decode_release_status("dec_u", "resolved", Some(&unknown)),
            None
        );
        assert_eq!(release_value("unknown", &none), None);
    }
}
