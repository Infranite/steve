//! What clients and plugin taps receive of a `steve.v1` session event. Inline base64 screenshots
//! and huge tool outputs stay in the database (fork and handoff read them there), while structured
//! `Part::Diff` previews and `ArtifactRef` images/files ship intact.

use serde_json::{Map, Value};
use steve_node_api::{Action, Part, ToolView};
use steve_types::{DecisionView, Said};

use crate::js::{slice, utf16_len};
use crate::wire::store::Obj;

const MAX: usize = 4000;

fn cut(s: &mut String) {
    if utf16_len(s) > MAX {
        *s = format!("{}…", slice(s, MAX));
    }
}

fn slim_tool(tool: &mut ToolView) {
    cut(&mut tool.title);
    if let Some(d) = &mut tool.description {
        cut(d);
    }
    if let Some(t) = &mut tool.target {
        cut(t);
    }
    if let Some(e) = &mut tool.error {
        cut(e);
    }
    if let Some(action) = &mut tool.action {
        match action {
            Action::Exec { command, .. } => cut(command),
            Action::Write { change_summary, .. } => cut(change_summary),
            Action::Search { query } => cut(query),
            Action::Fetch { url } => cut(url),
            Action::Unknown { summary } => cut(summary),
            Action::Tool { args, .. } => {
                *args = slim_value(std::mem::take(args));
            }
            Action::Read { .. } | Action::Delete { .. } | Action::Move { .. } => {}
        }
    }
    for part in &mut tool.result {
        match part {
            Part::Text { text } => cut(text),
            // Diffs and artifact references stay whole so the web renders diffs and fetches blobs.
            Part::Diff { .. } | Part::Image { .. } | Part::File { .. } => {}
        }
    }
}

fn is_inline_image(o: &Map<String, Value>) -> bool {
    o.get("type").and_then(Value::as_str) == Some("image")
        && (o.contains_key("data") || o.contains_key("source"))
}

fn slim_value(v: Value) -> Value {
    match v {
        Value::String(mut s) => {
            cut(&mut s);
            Value::String(s)
        }
        Value::Array(a) => Value::Array(a.into_iter().map(slim_value).collect()),
        Value::Object(o) => {
            if is_inline_image(&o) {
                let mut m = Map::new();
                m.insert("type".into(), Value::from("image"));
                return Value::Object(m);
            }
            let is_diff = o.get("type").and_then(Value::as_str) == Some("diff");
            Value::Object(
                o.into_iter()
                    .map(|(k, x)| {
                        let y = if is_diff && (k == "old" || k == "new") {
                            x
                        } else {
                            slim_value(x)
                        };
                        (k, y)
                    })
                    .collect(),
            )
        }
        other => other,
    }
}

/// Slims a `steve.v1` event payload for SSE / transcript API / plugin egress: replaces inline
/// base64 images with `{type:"image"}` and cuts strings over 4000 UTF-16 units (except
/// `Part::Diff` `old`/`new` fields) to 4000 + `…`. Never modifies or masks text content.
pub fn ev_out(kind: &str, mut d: Value) -> Value {
    if kind == steve_transcript::TOOL
        && let Some(tool_val) = d.get_mut("tool")
        && let Ok(mut tool) = serde_json::from_value::<ToolView>(tool_val.clone())
    {
        slim_tool(&mut tool);
        if let Ok(encoded) = serde_json::to_value(tool) {
            *tool_val = encoded;
            return d;
        }
    }
    slim_value(d)
}

/// Strips model-only untrusted-content fences from human-facing decision display text before
/// serving or streaming. Preserves `chan_message` reply drafts verbatim so optimistic-concurrency
/// draft edits keep matching, and never masks or redacts user/tool text.
pub fn strip_decision_view_fences(d: &mut DecisionView) {
    match &mut d.question {
        Said::Raw { text } => {
            *text = steve_core::strip_untrusted_fences(text);
        }
        Said::Key { template } => {
            steve_core::strip_decision_prompt_fences(template);
        }
    }
    if d.subject_type != "chan_message" && !d.draft.is_empty() {
        d.draft = steve_core::strip_untrusted_fences(&d.draft);
    }
    strip_decision_card_fences(&mut d.card, d.subject_type != "chan_message");
}

fn strip_decision_card_fences(card: &mut steve_types::DecisionCard, strip_body: bool) {
    card.title = steve_core::strip_untrusted_fences(&card.title);
    card.impact = steve_core::strip_untrusted_fences(&card.impact);
    if strip_body && !card.body.is_empty() {
        card.body = steve_core::strip_untrusted_fences(&card.body);
    }
    for opt in &mut card.options {
        opt.id = steve_core::strip_untrusted_fences(&opt.id);
        opt.label = steve_core::strip_untrusted_fences(&opt.label);
        opt.effect = steve_core::strip_untrusted_fences(&opt.effect);
    }
    for term in &mut card.terms {
        term.term = steve_core::strip_untrusted_fences(&term.term);
        term.plain = steve_core::strip_untrusted_fences(&term.plain);
    }
    for src in &mut card.sources {
        src.label = steve_core::strip_untrusted_fences(&src.label);
        if let Some(href) = &mut src.href {
            *href = steve_core::strip_untrusted_fences(href);
        }
    }
}

/// Strips model-only untrusted-content fences from a raw `Decision` JSON object returned by
/// decision settle routes. Never masks or redacts user/tool text.
pub fn strip_decision_obj_fences(o: &mut Obj) {
    let is_chan_message = o.get("subject_type").and_then(Value::as_str) == Some("chan_message");
    if let Some(Value::String(q)) = o.get_mut("question") {
        *q = steve_core::strip_untrusted_fences(q);
    }
    if let Some(qt) = o.get_mut("question_template")
        && let Ok(mut prompt) = serde_json::from_value::<steve_types::DecisionPrompt>(qt.clone())
    {
        steve_core::strip_decision_prompt_fences(&mut prompt);
        if let Ok(encoded) = serde_json::to_value(prompt) {
            *qt = encoded;
        }
    }
    if !is_chan_message
        && let Some(Value::String(draft)) = o.get_mut("draft")
        && !draft.is_empty()
    {
        *draft = steve_core::strip_untrusted_fences(draft);
    }
    if let Some(card_val) = o.get_mut("card")
        && let Ok(mut card) = serde_json::from_value::<steve_types::DecisionCard>(card_val.clone())
    {
        strip_decision_card_fences(&mut card, !is_chan_message);
        if let Ok(encoded) = serde_json::to_value(card) {
            *card_val = encoded;
        }
    }
}

/// Strips model-only untrusted-content fences from human-facing `goalsList` entries in item
/// detail responses for inline-fenced sources (`source.1 ∈ {"sig", "chan"}`), while explicitly
/// preserving trust provenance (`has_untrusted`, `editable_text`, `untrusted_context`) so goal
/// editing never escalates untrusted external content into trusted user instructions. Leaves
/// stored prompt-fenced goals in SQLite untouched for agents, and leaves non-inline sources
/// (`chat`, `manual`, `mail`, etc.) verbatim.
pub fn sanitize_item_text_for_display(
    text: &mut Obj,
    source_kind: Option<steve_types::ItemSourceKind>,
) {
    if !source_kind.is_some_and(steve_types::ItemSourceKind::supports_inline_untrusted_fences) {
        return;
    }
    if let Some(Value::Array(goals)) = text.get_mut("goalsList") {
        for g in goals {
            let Some(obj) = g.as_object_mut() else {
                continue;
            };
            let Some(raw) = obj.get("text").and_then(Value::as_str).map(str::to_owned) else {
                continue;
            };
            let parts = steve_core::split_goal_trust(&raw);
            let display = steve_core::strip_untrusted_fences(&raw);
            obj.insert("text".into(), Value::String(display));
            if !parts.untrusted.is_empty() {
                obj.insert("has_untrusted".into(), Value::Bool(true));
                obj.insert("editable_text".into(), Value::String(parts.user));
                obj.insert(
                    "untrusted_context".into(),
                    Value::String(parts.untrusted.join("\n\n")),
                );
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use steve_node_api::{
        ArtifactId, ArtifactRef, CallId, Digest, NetworkScope, SubtaskOrigin, SubtaskStatus,
        SubtaskView, ToolCategory, ToolOrigin, ToolPhase,
    };

    fn sample_tool(result: Vec<Part>, action: Option<Action>) -> Value {
        let tool = ToolView {
            id: CallId::new("t1").unwrap(),
            parent: None,
            origin: ToolOrigin::Harness,
            name: "Bash".into(),
            category: ToolCategory::Exec,
            title: "Bash ls".into(),
            description: None,
            target: None,
            phase: ToolPhase::Succeeded,
            action,
            evidence: None,
            result,
            error: None,
            duration_ms: None,
        };
        json!({ "tool": tool })
    }

    #[test]
    fn inline_screenshots_strip_base64_while_artifact_refs_stay() {
        let png = "iVBOR".repeat(60_000);
        let user = json!({
            "text": "look",
            "images": [
                { "type": "image", "data": png, "mimeType": "image/png" },
                { "type": "image", "source": { "type": "base64", "data": png } }
            ]
        });
        let out = ev_out("user", user);
        assert_eq!(
            out["images"],
            json!([{ "type": "image" }, { "type": "image" }])
        );
        assert!(out.to_string().len() < 120);

        let artifact = ArtifactRef {
            id: ArtifactId::new("art_1").unwrap(),
            sha256: Digest::sha256(b"png"),
            size: 42,
            mime: "image/png".into(),
        };
        let tool = sample_tool(
            vec![Part::Image {
                artifact: artifact.clone(),
            }],
            None,
        );
        let tool_out = ev_out("tool", tool);
        assert_eq!(tool_out["tool"]["result"][0]["type"], "image");
        assert_eq!(tool_out["tool"]["result"][0]["artifact"]["id"], "art_1");
    }

    #[test]
    fn long_text_cut_diffs_whole() {
        let long = "x".repeat(10_000);
        let file = "line\n".repeat(5000);
        let tool = sample_tool(
            vec![
                Part::Text { text: long.clone() },
                Part::Diff {
                    path: "a.rs".into(),
                    old: Some(file.clone()),
                    new: file.clone(),
                    added: 5000,
                    removed: 5000,
                },
            ],
            Some(Action::Tool {
                name: "steve_update".into(),
                args: json!({
                    "now": long,
                    "img": { "type": "image", "data": "base64", "mimeType": "image/png" }
                }),
            }),
        );
        let out = ev_out("tool", tool);
        assert_eq!(out["tool"]["title"], json!("Bash ls"));
        assert_eq!(
            utf16_len(
                out["tool"]["result"][0]["text"]
                    .as_str()
                    .unwrap_or_default()
            ),
            4001
        );
        assert_eq!(out["tool"]["result"][1]["old"], json!(file));
        assert_eq!(out["tool"]["result"][1]["new"], json!(file));
        assert_eq!(
            utf16_len(
                out["tool"]["action"]["args"]["now"]
                    .as_str()
                    .unwrap_or_default()
            ),
            4001
        );
        assert_eq!(
            out["tool"]["action"]["args"]["img"],
            json!({ "type": "image" })
        );
        assert_eq!(ev_out("system", Value::Null), Value::Null);
        let text = json!({ "role": "assistant", "message": "m1", "text": "hi" });
        assert_eq!(ev_out("text", text.clone()), text);
    }

    #[test]
    fn ev_out_preserves_urls_tokens_and_headers_verbatim_while_bounding_utf16() {
        let mut tool_val = sample_tool(
            vec![Part::Text {
                text: "output token=out_val_123 TOKEN_LIMIT=4000".into(),
            }],
            Some(Action::Exec {
                command: "curl -H \"Authorization: Bearer ghp_execVal123456\" \"https://api.example.com/items/42?id=item99&token=url_tok_99&api_key=exec_key_99\"".into(),
                cwd: None,
                network: NetworkScope::Unrestricted,
            }),
        );
        tool_val["tool"]["title"] = json!("Run TOKEN_LIMIT=4000 token=title_val_1");
        tool_val["tool"]["description"] = json!("Fetch with sk-descVal1234567890");
        tool_val["tool"]["target"] = json!("https://example.com/doc/88?token=target_val");
        tool_val["tool"]["error"] = json!("auth failed password=err_pw_123");
        let tool_out = ev_out("tool", tool_val);
        let tool_json = tool_out.to_string();
        for expected in [
            "out_val_123",
            "TOKEN_LIMIT=4000",
            "Authorization: Bearer ghp_execVal123456",
            "https://api.example.com/items/42?id=item99&token=url_tok_99&api_key=exec_key_99",
            "title_val_1",
            "sk-descVal1234567890",
            "https://example.com/doc/88?token=target_val",
            "err_pw_123",
        ] {
            assert!(
                tool_json.contains(expected),
                "missing verbatim {expected} in {tool_json}"
            );
        }
        assert!(!tool_json.contains("[REDACTED]"), "{tool_json}");

        let sub = SubtaskView {
            id: CallId::new("sub1").unwrap(),
            parent: None,
            external_id: None,
            origin: SubtaskOrigin::Subagent,
            status: SubtaskStatus::Running,
            title: "Check api_key=sub_title_val".into(),
            actor: None,
            model: None,
            progress: Some("Bearer ghp_subProgress123456".into()),
            summary: Some("token=sub_summary_val".into()),
            error: Some("password=sub_err_val".into()),
            can_cancel: false,
            duration_ms: None,
            usage: None,
        };
        let sub_json = ev_out("subtask", json!({ "subtask": sub })).to_string();
        for expected in [
            "sub_title_val",
            "Bearer ghp_subProgress123456",
            "sub_summary_val",
            "sub_err_val",
        ] {
            assert!(
                sub_json.contains(expected),
                "missing verbatim {expected} in {sub_json}"
            );
        }

        let perm_out = ev_out(
            "permission",
            json!({ "decision": "dec_1", "title": "git push origin main token=perm_tok_123" }),
        );
        assert_eq!(
            perm_out["title"],
            json!("git push origin main token=perm_tok_123")
        );

        let sys_out = ev_out(
            "system",
            json!({ "text": "Worker crashed with password=sys_pw_123", "faulted": true }),
        );
        assert_eq!(
            sys_out["text"],
            json!("Worker crashed with password=sys_pw_123")
        );

        let chunk = json!({ "role": "assistant", "message": "m1", "text": " world " });
        assert_eq!(ev_out("text", chunk.clone()), chunk);

        // UTF-16 length bounding still holds without altering prefixes.
        let long_tool = sample_tool(
            vec![Part::Text {
                text: format!("token=xyz_999  {}", "😀".repeat(2500)),
            }],
            Some(Action::Tool {
                name: "steve_update".into(),
                args: json!({ "now": "😀".repeat(2500) }),
            }),
        );
        let out = ev_out("tool", long_tool);
        assert_eq!(
            out["tool"]["action"]["args"]["now"],
            json!(format!("{}…", "😀".repeat(2000)))
        );
        let text = out["tool"]["result"][0]["text"].as_str().unwrap();
        assert!(text.starts_with("token=xyz_999  "), "{text}");
        assert_eq!(utf16_len(text), MAX + 1);
    }

    #[test]
    fn decision_and_item_display_sanitizers_strip_model_only_untrusted_fences() {
        use steve_modules::outbound::{UNTRUSTED_CLOSE, UNTRUSTED_OPEN, quote_untrusted};
        use steve_types::{
            CiFailedCheck, CiFailureCategory, CiFailureTarget, CiSuggestedAction, DecisionId,
            DecisionPrompt, DecisionStatus, DecisionTier, DecisionView, Millis, Said, WorkspaceId,
        };

        let fenced = format!("处理：{}", quote_untrusted("{\"repo\":\"acme/widget\"}"));
        let mut view = DecisionView {
            id: DecisionId::from("d_fence"),
            ws: WorkspaceId::from("default"),
            kind: "propose".into(),
            subject_type: "item".into(),
            subject_id: "ST-1".into(),
            item_id: None,
            session_id: None,
            question: Said::Raw {
                text: quote_untrusted("先给你方案"),
            },
            draft: fenced.clone(),
            options: vec!["yes".into(), "no".into()],
            status: DecisionStatus::Open,
            result: None,
            release_status: None,
            requested_by: "steve".into(),
            resolved_by: None,
            created: Millis(1),
            resolved: None,
            undo_until: None,
            space_id: None,
            tier: DecisionTier::Decide,
            folded: None,
            revision: 1,
            wait: None,
            card: steve_types::DecisionCard {
                title: quote_untrusted("先给你方案"),
                impact: quote_untrusted("影响"),
                body: fenced.clone(),
                sources: vec![steve_types::CardSource {
                    kind: steve_types::CardSourceKind::PullRequest,
                    label: quote_untrusted("PR #7"),
                    href: Some(quote_untrusted("https://example.com/pr/7")),
                }],
                options: vec![steve_types::CardOption {
                    id: quote_untrusted("yes"),
                    label: quote_untrusted("批准执行"),
                    effect: quote_untrusted("立即执行方案"),
                    recommended: true,
                }],
                terms: vec![steve_types::CardTerm {
                    term: quote_untrusted("worktree"),
                    plain: quote_untrusted("独立工作副本"),
                }],
                allow_free_text: false,
                fallback_used: false,
            },
            owner_user: None,
        };
        strip_decision_view_fences(&mut view);
        assert_eq!(view.draft, "处理：{\"repo\":\"acme/widget\"}");
        assert!(!view.draft.contains(UNTRUSTED_OPEN));
        assert!(!view.draft.contains(UNTRUSTED_CLOSE));
        assert_eq!(view.card.title, "先给你方案");
        assert_eq!(view.card.impact, "影响");
        assert_eq!(view.card.body, "处理：{\"repo\":\"acme/widget\"}");
        assert_eq!(view.card.options[0].id, "yes");
        assert_eq!(view.card.options[0].label, "批准执行");
        assert_eq!(view.card.options[0].effect, "立即执行方案");
        assert_eq!(view.card.terms[0].term, "worktree");
        assert_eq!(view.card.terms[0].plain, "独立工作副本");
        assert_eq!(view.card.sources[0].label, "PR #7");
        assert_eq!(
            view.card.sources[0].href.as_deref(),
            Some("https://example.com/pr/7")
        );
        let card_json = serde_json::to_string(&view.card).unwrap();
        assert!(!card_json.contains(UNTRUSTED_OPEN), "{card_json}");
        assert!(!card_json.contains(UNTRUSTED_CLOSE), "{card_json}");
        assert_eq!(
            view.question,
            Said::Raw {
                text: "先给你方案".into()
            }
        );

        // Structured DecisionPrompt (Said::Key) must also have embedded fence markers stripped.
        let mut key_view = view.clone();
        key_view.question = Said::Key {
            template: DecisionPrompt::CiFailureProposal {
                repo: "acme/widget".into(),
                target: CiFailureTarget::PullRequest {
                    number: 42,
                    title: Some(format!("Fix {UNTRUSTED_CLOSE} bug")),
                    branch: Some(format!("feat/{UNTRUSTED_OPEN}branch")),
                },
                head_sha: Some("abcdef1".into()),
                url: None,
                failed: vec![CiFailedCheck {
                    name: format!("lint {UNTRUSTED_CLOSE}"),
                    conclusion: Some("failure".into()),
                    url: None,
                }],
                category: CiFailureCategory::CodeFailure,
                suggested_action: CiSuggestedAction::FixCode,
                configured_goal: Some(format!("仅重跑 {UNTRUSTED_OPEN}")),
            },
        };
        strip_decision_view_fences(&mut key_view);
        let key_json = serde_json::to_string(&key_view.question).unwrap();
        assert!(!key_json.contains(UNTRUSTED_OPEN), "{key_json}");
        assert!(!key_json.contains(UNTRUSTED_CLOSE), "{key_json}");

        let mut dec_obj = Obj::new();
        dec_obj.insert("subject_type".into(), json!("item"));
        dec_obj.insert(
            "question_template".into(),
            json!({
                "code": "ci_failure_proposal",
                "repo": "acme/widget",
                "target": { "kind": "branch", "name": format!("main{UNTRUSTED_CLOSE}") },
                "failed": [],
                "category": "code_failure",
                "suggested_action": "fix_code"
            }),
        );
        strip_decision_obj_fences(&mut dec_obj);
        let dec_obj_json = serde_json::to_string(&dec_obj).unwrap();
        assert!(!dec_obj_json.contains(UNTRUSTED_CLOSE), "{dec_obj_json}");

        let mut item_text = Obj::new();
        item_text.insert(
            "goalsList".into(),
            json!([
                {"version": 1, "text": fenced, "created": 1},
                {"version": 2, "text": "纯用户目标", "created": 2}
            ]),
        );
        sanitize_item_text_for_display(&mut item_text, Some(steve_types::ItemSourceKind::Sig));
        assert_eq!(
            item_text["goalsList"][0]["text"],
            json!("处理：{\"repo\":\"acme/widget\"}")
        );
        assert_eq!(item_text["goalsList"][0]["has_untrusted"], json!(true));
        assert_eq!(item_text["goalsList"][0]["editable_text"], json!("处理："));
        assert_eq!(
            item_text["goalsList"][0]["untrusted_context"],
            json!("{\"repo\":\"acme/widget\"}")
        );
        assert_eq!(item_text["goalsList"][1]["text"], json!("纯用户目标"));
        assert!(item_text["goalsList"][1].get("has_untrusted").is_none());

        // Non-inline sources (`chat`, `manual`, `mail`) must keep text verbatim and never split out
        // `editable_text` even when the body contains literal fence markers.
        for non_inline in [
            Some(steve_types::ItemSourceKind::Chat),
            Some(steve_types::ItemSourceKind::Manual),
            Some(steve_types::ItemSourceKind::Mail),
            None,
        ] {
            let mut raw_item = Obj::new();
            raw_item.insert(
                "goalsList".into(),
                json!([{"version": 1, "text": fenced, "created": 1}]),
            );
            sanitize_item_text_for_display(&mut raw_item, non_inline);
            assert_eq!(raw_item["goalsList"][0]["text"], json!(fenced));
            assert!(raw_item["goalsList"][0].get("has_untrusted").is_none());
            assert!(raw_item["goalsList"][0].get("editable_text").is_none());
        }
    }
}
