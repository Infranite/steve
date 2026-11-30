//! What clients and plugin taps receive of a `steve.v1` session event. Inline base64 screenshots
//! and huge tool outputs stay in the database (fork and handoff read them there), while structured
//! `Part::Diff` previews and `ArtifactRef` images/files ship intact.

use serde_json::{Map, Value};
use steve_core::thread::redact_and_bound;
use steve_node_api::{Action, Part, SubtaskView, ToolView};
use steve_types::{DecisionView, Said};

use crate::js::{slice, utf16_len};
use crate::wire::store::Obj;

const MAX: usize = 4000;

fn cut(s: &mut String) {
    if utf16_len(s) > MAX {
        *s = format!("{}…", slice(s, MAX));
    }
}

fn redact_field(s: &mut String) {
    *s = redact_and_bound(s, usize::MAX);
    cut(s);
}

fn slim_tool(tool: &mut ToolView) {
    redact_field(&mut tool.title);
    if let Some(d) = &mut tool.description {
        redact_field(d);
    }
    if let Some(t) = &mut tool.target {
        redact_field(t);
    }
    if let Some(e) = &mut tool.error {
        redact_field(e);
    }
    if let Some(action) = &mut tool.action {
        match action {
            Action::Exec { command, .. } => redact_field(command),
            Action::Write { change_summary, .. } => redact_field(change_summary),
            Action::Search { query } => redact_field(query),
            Action::Fetch { url } => redact_field(url),
            Action::Unknown { summary } => redact_field(summary),
            Action::Tool { args, .. } => {
                *args = slim_redacted_value(std::mem::take(args));
            }
            Action::Read { .. } | Action::Delete { .. } | Action::Move { .. } => {}
        }
    }
    for part in &mut tool.result {
        match part {
            Part::Text { text } => redact_field(text),
            // Diffs and artifact references stay whole so the web renders diffs and fetches blobs.
            Part::Diff { .. } | Part::Image { .. } | Part::File { .. } => {}
        }
    }
}

fn slim_subtask(subtask: &mut SubtaskView) {
    redact_field(&mut subtask.title);
    if let Some(p) = &mut subtask.progress {
        redact_field(p);
    }
    if let Some(s) = &mut subtask.summary {
        redact_field(s);
    }
    if let Some(e) = &mut subtask.error {
        redact_field(e);
    }
}

fn is_inline_image(o: &Map<String, Value>) -> bool {
    o.get("type").and_then(Value::as_str) == Some("image")
        && (o.contains_key("data") || o.contains_key("source"))
}

fn slim_value_with(v: Value, on_str: fn(&mut String)) -> Value {
    match v {
        Value::String(mut s) => {
            on_str(&mut s);
            Value::String(s)
        }
        Value::Array(a) => {
            Value::Array(a.into_iter().map(|x| slim_value_with(x, on_str)).collect())
        }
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
                            slim_value_with(x, on_str)
                        };
                        (k, y)
                    })
                    .collect(),
            )
        }
        other => other,
    }
}

fn slim_value(v: Value) -> Value {
    slim_value_with(v, cut)
}

fn slim_redacted_value(v: Value) -> Value {
    slim_value_with(v, redact_field)
}

/// Slims a `steve.v1` event payload for SSE / transcript API / plugin egress: replaces inline
/// base64 images with `{type:"image"}`, redacts credential patterns in tool, subtask,
/// permission, and system display text via `redact_and_bound`, and bounds strings over 4000 units
/// (leaving `Part::Diff` `old`/`new` fields and streaming `text` whitespace intact).
pub fn ev_out(kind: &str, mut d: Value) -> Value {
    if kind == steve_transcript::TOOL {
        if let Some(tool_val) = d.get_mut("tool")
            && let Ok(mut tool) = serde_json::from_value::<ToolView>(tool_val.clone())
        {
            slim_tool(&mut tool);
            if let Ok(encoded) = serde_json::to_value(tool) {
                *tool_val = encoded;
                return d;
            }
        }
        return slim_redacted_value(d);
    }
    if kind == steve_transcript::SUBTASK {
        if let Some(sub_val) = d.get_mut("subtask")
            && let Ok(mut subtask) = serde_json::from_value::<SubtaskView>(sub_val.clone())
        {
            slim_subtask(&mut subtask);
            if let Ok(encoded) = serde_json::to_value(subtask) {
                *sub_val = encoded;
                return d;
            }
        }
        return slim_redacted_value(d);
    }
    if kind == "permission" {
        if let Some(Value::String(title)) = d.get_mut("title") {
            redact_field(title);
        }
        return slim_value(d);
    }
    if kind == "system" {
        if let Some(Value::String(text)) = d.get_mut("text") {
            redact_field(text);
        }
        return slim_value(d);
    }
    slim_value(d)
}

/// Redacts credential patterns in human-facing decision display text before serving or streaming.
/// Preserves `chan_message` reply drafts verbatim so optimistic-concurrency draft edits keep matching.
pub fn redact_decision_view(d: &mut DecisionView) {
    if let Said::Raw { text } = &mut d.question {
        redact_field(text);
    }
    if d.subject_type == "tool_call" && !d.draft.is_empty() {
        redact_field(&mut d.draft);
    }
}

/// Redacts credential patterns in a raw `Decision` JSON object returned by decision settle routes.
pub fn redact_decision_obj(o: &mut Obj) {
    let is_tool_call = o.get("subject_type").and_then(Value::as_str) == Some("tool_call");
    if let Some(Value::String(q)) = o.get_mut("question") {
        redact_field(q);
    }
    if is_tool_call
        && let Some(Value::String(draft)) = o.get_mut("draft")
        && !draft.is_empty()
    {
        redact_field(draft);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use steve_node_api::{
        ArtifactId, ArtifactRef, CallId, Digest, ToolCategory, ToolOrigin, ToolPhase,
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
    fn ev_out_redacts_secrets_and_counts_metric_without_trimming_streaming_text() {
        use steve_node_api::{NetworkScope, SubtaskOrigin, SubtaskStatus};
        use steve_types::{DecisionId, DecisionStatus, DecisionTier, Millis, WorkspaceId};

        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let metric_value = |text: &str| -> u64 {
            text.lines()
                .find_map(|line| {
                    line.strip_prefix("steve_thread_progress_redactions_total ")
                        .and_then(|v| v.trim().parse::<u64>().ok())
                })
                .unwrap_or(0)
        };

        metrics::with_local_recorder(&recorder, || {
            let tool = sample_tool(
                vec![
                    Part::Text {
                        text: "output token=out_secret_123".into(),
                    },
                    Part::Diff {
                        path: "src/lib.rs".into(),
                        old: Some("let token=\"keep_diff_context\";".into()),
                        new: "let token=\"keep_diff_context\";".into(),
                        added: 0,
                        removed: 0,
                    },
                ],
                Some(Action::Exec {
                    command: "curl -H \"Authorization: Bearer ghp_execSecret123456\" \"https://api.example.com?api_key=exec_key_99\"".into(),
                    cwd: None,
                    network: NetworkScope::Unrestricted,
                }),
            );
            let mut tool_val = tool;
            tool_val["tool"]["title"] = json!("Run token=title_secret_1");
            tool_val["tool"]["description"] = json!("Fetch with sk-descSecret1234567890");
            tool_val["tool"]["target"] = json!("https://example.com?token=target_secret");
            tool_val["tool"]["error"] = json!("auth failed password=err_pw_123");
            let tool_out = ev_out("tool", tool_val);
            let tool_json = tool_out.to_string();
            for leaked in [
                "out_secret_123",
                "ghp_execSecret123456",
                "exec_key_99",
                "title_secret_1",
                "sk-descSecret1234567890",
                "target_secret",
                "err_pw_123",
            ] {
                assert!(
                    !tool_json.contains(leaked),
                    "leaked {leaked} in {tool_json}"
                );
            }
            assert!(tool_json.contains("[REDACTED]"), "{tool_json}");
            assert!(
                tool_out["tool"]["result"][1]["old"]
                    .as_str()
                    .unwrap()
                    .contains("keep_diff_context")
            );

            let tool_args_ev = sample_tool(
                vec![],
                Some(Action::Tool {
                    name: "custom".into(),
                    args: json!({
                        "cmd": "Authorization: Basic dXNlcjpwYXNz",
                        "pem": "-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAK\n-----END RSA PRIVATE KEY-----"
                    }),
                }),
            );
            let tool_args_json = ev_out("tool", tool_args_ev).to_string();
            assert!(!tool_args_json.contains("dXNlcjpwYXNz"), "{tool_args_json}");
            assert!(!tool_args_json.contains("MIIEowIBAAK"), "{tool_args_json}");

            let sub = SubtaskView {
                id: CallId::new("sub1").unwrap(),
                parent: None,
                external_id: None,
                origin: SubtaskOrigin::Subagent,
                status: SubtaskStatus::Running,
                title: "Check api_key=sub_title_secret".into(),
                actor: None,
                model: None,
                progress: Some("Bearer ghp_subProgress123456".into()),
                summary: Some("token=sub_summary_secret".into()),
                error: Some("password=sub_err_secret".into()),
                can_cancel: false,
                duration_ms: None,
                usage: None,
            };
            let sub_json = ev_out("subtask", json!({ "subtask": sub })).to_string();
            for leaked in [
                "sub_title_secret",
                "ghp_subProgress123456",
                "sub_summary_secret",
                "sub_err_secret",
            ] {
                assert!(!sub_json.contains(leaked), "leaked {leaked} in {sub_json}");
            }

            let perm_out = ev_out(
                "permission",
                json!({ "decision": "dec_1", "title": "git push origin main token=perm_tok_123" }),
            );
            assert_eq!(
                perm_out["title"],
                json!("git push origin main token=[REDACTED]")
            );

            let sys_out = ev_out(
                "system",
                json!({ "text": "Worker crashed with password=sys_pw_123", "faulted": true }),
            );
            assert_eq!(
                sys_out["text"],
                json!("Worker crashed with password=[REDACTED]")
            );

            // Streaming text deltas preserve leading/trailing whitespace and do not mutate text.
            let chunk = json!({ "role": "assistant", "message": "m1", "text": " world " });
            assert_eq!(ev_out("text", chunk.clone()), chunk);

            let mut dec_view = DecisionView {
                id: DecisionId::from("dec_tool".to_string()),
                ws: WorkspaceId::from("default".to_string()),
                kind: "approve".into(),
                subject_type: "tool_call".into(),
                subject_id: "p1".into(),
                item_id: None,
                session_id: None,
                question: Said::Raw {
                    text: "允许执行：curl -H \"Authorization: Bearer ghp_decSecret123456\"".into(),
                },
                draft: "{\n  \"command\": \"curl token=draft_secret_99\"\n}".into(),
                options: vec![],
                status: DecisionStatus::Open,
                result: None,
                requested_by: "dev".into(),
                resolved_by: None,
                created: Millis(1),
                resolved: None,
                undo_until: None,
                space_id: None,
                tier: DecisionTier::Decide,
                folded: None,
                revision: 1,
                wait: None,
            };
            let before_idempotent = metric_value(&handle.render());
            redact_decision_view(&mut dec_view);
            let after_first = metric_value(&handle.render());
            assert!(after_first > before_idempotent);
            redact_decision_view(&mut dec_view);
            let after_second = metric_value(&handle.render());
            assert_eq!(
                after_second, after_first,
                "repeated redaction must be idempotent and not double-count"
            );
            let Said::Raw { text } = &dec_view.question else {
                panic!("expected raw question");
            };
            assert!(!text.contains("ghp_decSecret123456"), "{text}");
            assert!(
                !dec_view.draft.contains("draft_secret_99"),
                "{}",
                dec_view.draft
            );

            // Channel reply drafts stay untouched for optimistic concurrency matching.
            let mut chat_draft = dec_view.clone();
            chat_draft.subject_type = "chan_message".into();
            chat_draft.draft = "token=keep_reply_draft".into();
            redact_decision_view(&mut chat_draft);
            assert_eq!(chat_draft.draft, "token=keep_reply_draft");

            let mut obj = Obj::new();
            obj.insert("subject_type".into(), json!("tool_call"));
            obj.insert("question".into(), json!("允许执行：api_key=obj_key_123"));
            obj.insert("draft".into(), json!("password=obj_pw_123"));
            redact_decision_obj(&mut obj);
            assert_eq!(obj["question"], json!("允许执行：api_key=[REDACTED]"));
            assert_eq!(obj["draft"], json!("password=[REDACTED]"));
        });

        let final_count = metric_value(&handle.render());
        assert!(
            final_count >= 12,
            "expected multiple redactions, got {final_count}"
        );
    }

    #[test]
    fn redact_field_enforces_utf16_bound_on_surrogate_pairs() {
        let tool = sample_tool(
            vec![Part::Text {
                text: format!("token=xyz_999  {}", "😀".repeat(2500)),
            }],
            Some(Action::Tool {
                name: "steve_update".into(),
                args: json!({
                    "now": "😀".repeat(2500),
                    "secret": "token=abc_123"
                }),
            }),
        );

        let out = ev_out("tool", tool);
        assert_eq!(
            out["tool"]["action"]["args"]["now"],
            json!(format!("{}…", "😀".repeat(2000)))
        );
        assert_eq!(
            out["tool"]["action"]["args"]["secret"],
            json!("token=[REDACTED]")
        );
        let text = out["tool"]["result"][0]["text"].as_str().unwrap();
        assert!(!text.contains("xyz_999"), "{text}");
        assert_eq!(text, format!("token=[REDACTED]  {}…", "😀".repeat(1991)));
        assert_eq!(utf16_len(text), MAX + 1);
    }
}
