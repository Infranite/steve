//! What clients and plugin taps receive of a `steve.v1` session event. Inline base64 screenshots
//! and huge tool outputs stay in the database (fork and handoff read them there), while structured
//! `Part::Diff` previews and `ArtifactRef` images/files ship intact.

use serde_json::{Map, Value};
use steve_node_api::{Action, Part, ToolView};

use crate::js::{slice, utf16_len};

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
}
