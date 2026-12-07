//! Notifications: typed `thread_notices` rows (no longer `messages(space='notify')` or
//! `settings.noticeDismissed`). A failure also leaves one line in the main conversation pointing
//! back at it (`meta.notice.ref`). Closing a notice or superseding a release failure emits
//! `WorkEvent::Message` for that host line inside the same store transaction.

use std::collections::HashSet;

use serde_json::{Value, json};

use crate::bus::Bus;
use crate::error::BResult;
use crate::wire::store::{Obj, StoreBackend};

/// Maximum notice rows scanned when filtering visible conversation messages.
const WINDOW: i64 = 500;

fn notice_of<'a>(m: &'a Obj, k: &str) -> Option<&'a str> {
    m.get("meta")
        .and_then(|x| x.get("notice"))
        .and_then(|n| n.get(k))
        .and_then(Value::as_str)
}

/// Ids of closed alerts/notices dismissed by hand (for `GET /api/shell`).
pub fn dismissed(r: &StoreBackend, ws: &str) -> BResult<Vec<String>> {
    r.notices_dismissed(ws)
}

/// The user closes a notice (a notice id, its line in the conversation, or an alert/decision id).
pub fn dismiss(r: &StoreBackend, ws: &str, id: &str) -> BResult<()> {
    r.notices_dismiss(ws, id, None)?;
    Ok(())
}

/// Post a typed notice via the backend; returns the notice row id.
pub fn notify(
    r: &StoreBackend,
    ws: &str,
    kind: &str,
    class: steve_store::notify::NoticeClass<'_>,
    text: &str,
) -> BResult<String> {
    r.notices_post(ws, kind, class, text)
}
fn param_str<'a>(params: Option<&'a Value>, k: &str) -> &'a str {
    params
        .and_then(|v| v.get(k))
        .and_then(Value::as_str)
        .unwrap_or("")
}

fn param_num(params: Option<&Value>, k: &str) -> String {
    params
        .and_then(|v| v.get(k))
        .map(|v| match v {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        })
        .unwrap_or_default()
}

fn archived_ids(params: Option<&Value>) -> String {
    let sep = steve_i18n::t!("hub.store.list_sep");
    match params.and_then(|v| v.get("ids")) {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(&sep),
        Some(Value::String(s)) => s.replace('、', &sep),
        _ => String::new(),
    }
}

/// Render a notice's text in the request's language when it carries a structured code; otherwise
/// return the stored text unchanged.
pub fn render_notice(code: Option<&str>, params: Option<&Value>, stored: &str) -> String {
    match code {
        Some("hub.notice.disk_low") => steve_i18n::t!(
            "hub.notice.disk_low",
            free = param_str(params, "free"),
            low = param_str(params, "low"),
            floor = param_str(params, "floor")
        ),
        Some("hub.notice.disk_floor") => steve_i18n::t!(
            "hub.notice.disk_floor",
            free = param_str(params, "free"),
            floor = param_str(params, "floor")
        ),
        Some("hub.notice.archived") => steve_i18n::t!(
            "hub.notice.archived",
            n = param_num(params, "n"),
            days = param_str(params, "days"),
            ids = archived_ids(params)
        ),
        Some("hub.notice.archived_more") => steve_i18n::t!(
            "hub.notice.archived_more",
            n = param_num(params, "n"),
            days = param_str(params, "days"),
            ids = archived_ids(params)
        ),
        Some("hub.notice.bot_notice_rate_limited") => steve_i18n::t!(
            "hub.notice.bot_notice_rate_limited",
            space = param_str(params, "space"),
            limit = param_num(params, "limit"),
            suppressed = param_num(params, "suppressed"),
            latest = param_str(params, "latest")
        ),
        Some("hub.notice.not_released") => {
            steve_i18n::t!(
                "hub.notice.not_released",
                reason = param_str(params, "reason")
            )
        }
        Some("hub.notice.not_released_then") => steve_i18n::t!(
            "hub.notice.not_released_then",
            reason = param_str(params, "reason"),
            then = param_str(params, "then")
        ),
        Some("hub.notice.trigger_guard_probe") => steve_i18n::t!(
            "hub.notice.trigger_guard_probe",
            sender = param_str(params, "sender"),
            space = param_str(params, "space"),
            excerpt = param_str(params, "excerpt"),
            why = param_str(params, "why")
        ),
        Some("hub.notice.trigger_guard_unsure") => steve_i18n::t!(
            "hub.notice.trigger_guard_unsure",
            sender = param_str(params, "sender"),
            space = param_str(params, "space"),
            excerpt = param_str(params, "excerpt"),
            why = param_str(params, "why")
        ),
        Some("hub.notice.trigger_unsendable") => {
            let err_raw = param_str(params, "error");
            let err = if err_raw.is_empty() {
                steve_i18n::t!("hub.notice.no_reason")
            } else {
                err_raw.to_owned()
            };
            steve_i18n::t!(
                "hub.notice.trigger_unsendable",
                provider = param_str(params, "provider"),
                account = param_str(params, "account"),
                error = err
            )
        }
        Some("hub.node.disk_low") => steve_i18n::t!(
            "hub.node.disk_low",
            name = param_str(params, "name"),
            free = param_str(params, "free")
        ),
        Some("hub.node.handed_over") => steve_i18n::t!(
            "hub.node.handed_over",
            name = param_str(params, "name"),
            minutes = param_num(params, "minutes")
        ),
        Some("hub.node.harness_auto_upgraded") => steve_i18n::t!(
            "hub.node.harness_auto_upgraded",
            node = param_str(params, "node"),
            harness = param_str(params, "harness"),
            versions = param_str(params, "versions")
        ),
        Some("hub.node.harness_auto_upgrade_failed") => steve_i18n::t!(
            "hub.node.harness_auto_upgrade_failed",
            node = param_str(params, "node"),
            harness = param_str(params, "harness"),
            error = param_str(params, "error")
        ),
        Some("hub.node.harness_upgraded") => steve_i18n::t!(
            "hub.node.harness_upgraded",
            node = param_str(params, "node"),
            harness = param_str(params, "harness"),
            versions = param_str(params, "versions")
        ),
        Some("hub.node.harness_upgrade_failed") => steve_i18n::t!(
            "hub.node.harness_upgrade_failed",
            node = param_str(params, "node"),
            harness = param_str(params, "harness"),
            error = param_str(params, "error")
        ),
        Some("hub.node.takeover_suspected") => {
            steve_i18n::t!(
                "hub.node.takeover_suspected",
                name = param_str(params, "name")
            )
        }
        Some("hub.notice.outbox_dead") => steve_i18n::t!(
            "hub.notice.outbox_dead",
            consumer = param_str(params, "consumer"),
            topic = param_str(params, "topic"),
            why = param_str(params, "why")
        ),
        Some("hub.health.channel_inbound_silent") => steve_i18n::t!(
            "hub.health.channel_inbound_silent",
            name = param_str(params, "name"),
            hours = param_num(params, "hours"),
            threshold = param_num(params, "threshold")
        ),
        Some("hub.health.channel_disconnected") => steve_i18n::t!(
            "hub.health.channel_disconnected",
            name = param_str(params, "name"),
            status = param_str(params, "status")
        ),
        Some("hub.health.channel_outbound_failures") => steve_i18n::t!(
            "hub.health.channel_outbound_failures",
            name = param_str(params, "name"),
            count = param_num(params, "count")
        ),
        Some("hub.health.disk_low") => steve_i18n::t!(
            "hub.health.disk_low",
            node = param_str(params, "node"),
            volume = param_str(params, "volume"),
            free_gb = param_str(params, "free_gb")
        ),
        Some("hub.health.disk_floor") => steve_i18n::t!(
            "hub.health.disk_floor",
            node = param_str(params, "node"),
            volume = param_str(params, "volume"),
            free_gb = param_str(params, "free_gb")
        ),
        Some("hub.health.node_outdated") => steve_i18n::t!(
            "hub.health.node_outdated",
            node = param_str(params, "node"),
            node_version = param_str(params, "node_version"),
            hub_version = param_str(params, "hub_version")
        ),
        Some("hub.health.node_offline") => steve_i18n::t!(
            "hub.health.node_offline",
            node = param_str(params, "node"),
            minutes = param_num(params, "minutes")
        ),
        Some("hub.health.orphan_resources") => steve_i18n::t!(
            "hub.health.orphan_resources",
            processes = param_num(params, "processes"),
            agents = param_num(params, "agents")
        ),
        Some("hub.health.reclaimed_closed_item") => steve_i18n::t!(
            "hub.health.reclaimed_closed_item",
            actor = param_str(params, "actor"),
            target = param_str(params, "target"),
            pgid = param_str(params, "pgid"),
            item_id = param_str(params, "item_id")
        ),
        Some("hub.health.reclaimed_rehearsal_process") => steve_i18n::t!(
            "hub.health.reclaimed_rehearsal_process",
            actor = param_str(params, "actor"),
            target = param_str(params, "target"),
            pgid = param_str(params, "pgid")
        ),
        Some("hub.health.reclaimed_rehearsal_agent") => steve_i18n::t!(
            "hub.health.reclaimed_rehearsal_agent",
            actor = param_str(params, "actor"),
            target = param_str(params, "target")
        ),
        Some("hub.health.reclaimed_orphan_process") => steve_i18n::t!(
            "hub.health.reclaimed_orphan_process",
            actor = param_str(params, "actor"),
            target = param_str(params, "target"),
            pgid = param_str(params, "pgid")
        ),
        Some("hub.health.reclaim_failed") => steve_i18n::t!(
            "hub.health.reclaim_failed",
            actor = param_str(params, "actor"),
            target = param_str(params, "target"),
            pgid = param_str(params, "pgid"),
            error = param_str(params, "error")
        ),
        Some("hub.health.plugin_credential") => steve_i18n::t!(
            "hub.health.plugin_credential",
            name = param_str(params, "name")
        ),
        _ => stored.to_owned(),
    }
}

/// The latest notices, newest first (ties: later insert first), at most `limit`.
pub fn list(r: &StoreBackend, ws: &str, limit: i64) -> BResult<Vec<Value>> {
    let rows = r.notices_list(ws, limit.max(0))?;
    Ok(rows
        .into_iter()
        .map(|n| {
            let text = render_notice(n.code.as_deref(), n.params.as_ref(), &n.text);
            json!({
                "id": n.id,
                "kind": n.kind,
                "level": n.level,
                "text": text,
                "item_id": n.item_id,
                "created": n.created,
                "closed": n.closed_at.is_some(),
            })
        })
        .collect())
}

/// What the conversation said about `q` (`GET /api/thread/search`), newest first.
pub fn thread_search(r: &StoreBackend, ws: &str, q: &str, limit: i64) -> BResult<Vec<Obj>> {
    let msgs = r.messages_search(ws, "steve", q, limit)?;
    visible(r, ws, msgs)
}

fn render_message_text(meta: &Value, stored: &str) -> Option<String> {
    if let Some(notice) = meta.get("notice")
        && let Some(code) = notice.get("code").and_then(Value::as_str)
    {
        return Some(render_notice(Some(code), notice.get("params"), stored));
    }
    if meta.get("onboard") == Some(&Value::Bool(true)) {
        return Some(steve_i18n::t!("hub.onboard.welcome"));
    }
    None
}

/// Render a projected main-conversation [`steve_types::MessageView`] in the request's language.
pub fn localize_message_view(v: &mut steve_types::MessageView) {
    let Ok(meta) = serde_json::to_value(&v.meta) else {
        return;
    };
    if let Some(text) = render_message_text(&meta, &v.text) {
        v.text = text;
    }
}

fn visible(r: &StoreBackend, ws: &str, msgs: Vec<Obj>) -> BResult<Vec<Obj>> {
    let shut: HashSet<String> = r
        .notices_list(ws, WINDOW)?
        .into_iter()
        .filter(|n| n.closed_at.is_some())
        .map(|n| n.id)
        .collect();
    Ok(msgs
        .into_iter()
        .filter(|m| !notice_of(m, "ref").is_some_and(|id| shut.contains(id)))
        /* flow-back folded into an item's card, notices that belong to the notifications */
        .filter(|m| {
            !m.get("meta")
                .and_then(|x| x.get("hidden"))
                .is_some_and(|h| h.as_bool() == Some(true))
        })
        /* a notice's line in the conversation and the onboarding welcome follow the reader's language */
        .map(|mut m| {
            if let Some(meta) = m.get("meta") {
                let stored = m.get("text").and_then(Value::as_str).unwrap_or_default();
                if let Some(text) = render_message_text(meta, stored) {
                    m.insert("text".into(), Value::String(text));
                }
            }
            m
        })
        .collect())
}

/// Missing cursors start at zero so existing notifications can be read without a write.
pub fn seen(r: &StoreBackend, ws: &str, user: &str) -> BResult<i64> {
    r.member_notify_seen_at(ws, user)
}

/// Everything up to `at` has been seen by `user` (monotonic `max(existing, at)`); publishes
/// `settings` only when the stored cursor actually advances.
pub fn mark_seen(r: &StoreBackend, bus: &Bus, ws: &str, user: &str, at: i64) -> BResult<i64> {
    let (seen, advanced) = r.mark_member_notify_seen(ws, user, at)?;
    if advanced {
        bus.publish(steve_types::DomainEvent::from(
            steve_types::ConfigEvent::Settings {
                ws: ws.into(),
                id: {
                    let value: String = ws.into();
                    steve_types::WorkspaceId::from(value)
                },
            },
        ));
    }
    Ok(seen)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, StoreBackend) {
        let dir = tempfile::tempdir().unwrap();
        let s =
            steve_store::Store::open(dir.path().join("steve.sqlite3"), steve_store::NoPublisher)
                .unwrap();
        s.ensure_workspace().unwrap();
        (dir, StoreBackend(s))
    }

    fn closed_of(r: &StoreBackend) -> Vec<(String, bool)> {
        list(r, "default", 100)
            .expect("list")
            .iter()
            .map(|n| {
                (
                    n["text"].as_str().unwrap_or_default().into(),
                    n["closed"] == json!(true),
                )
            })
            .collect()
    }

    #[test]
    fn a_later_release_of_the_item_closes_the_failure() {
        use steve_store::notify::NoticeClass;

        let (_d, r) = store();
        notify(
            &r,
            "default",
            "release",
            NoticeClass::item_fail("ST-16"),
            "没有发布：冲突",
        )
        .expect("notify");
        notify(
            &r,
            "default",
            "release",
            NoticeClass::item_fail("ST-9"),
            "没有发布：别的",
        )
        .expect("notify");
        notify(
            &r,
            "default",
            "release",
            NoticeClass::success(Some("ST-16")),
            "已发布",
        )
        .expect("notify");
        assert_eq!(
            closed_of(&r),
            [
                ("已发布".into(), false),
                ("没有发布：别的".into(), false),
                ("没有发布：冲突".into(), true)
            ]
        );
    }

    /// Notices use the request language for structured codes and preserve uncoded text.
    #[test]
    fn notices_by_language() {
        use steve_store::notify::{NoticeCause, NoticeClass};

        let (_d, r) = store();
        r.notices_post_with_code(
            "default",
            "disk",
            NoticeClass::info(None),
            "Device “studio” has only 3 GB left on its project disk.",
            Some("hub.node.disk_low"),
            Some(&json!({"name": "studio", "free": "3 GB"})),
        )
        .expect("notify");
        r.notices_post_with_code(
            "default",
            "archive",
            NoticeClass::info(None),
            "Archived 4 items finished 30 days ago or more: ST-1, ST-2, ST-3 and more",
            Some("hub.notice.archived_more"),
            Some(&json!({"n": 4, "days": "30", "ids": ["ST-1", "ST-2", "ST-3"]})),
        )
        .expect("notify");
        // preserve the text of an existing historical notice without code
        notify(
            &r,
            "default",
            "system",
            NoticeClass::itemless_fail(NoticeCause::OutboxDead {
                consumer_id: "test_uncoded_system",
            }),
            "自定义系统提醒",
        )
        .expect("notify");
        notify(
            &r,
            "default",
            "release",
            NoticeClass::item_fail("ST-1"),
            "没有发布：冲突",
        )
        .expect("notify");
        let en = steve_i18n::with(steve_i18n::EN, || closed_of(&r));
        let en_texts: Vec<_> = en.iter().map(|x| x.0.as_str()).collect();
        assert_eq!(
            en_texts,
            [
                "没有发布：冲突",
                "自定义系统提醒",
                "Archived 4 items finished 30 days ago or more: ST-1, ST-2, ST-3 and more",
                "Device “studio” has only 3 GB left on its project disk. Free some space on that machine, or check it on the devices page."
            ]
        );
        let zh = steve_i18n::with(steve_i18n::ZH_CN, || closed_of(&r));
        let zh_texts: Vec<_> = zh.iter().map(|x| x.0.as_str()).collect();
        assert_eq!(
            zh_texts,
            [
                "没有发布：冲突",
                "自定义系统提醒",
                "自动归档了 4 件完成满 30 天的事项：ST-1、ST-2、ST-3 等",
                "设备「studio」的项目磁盘只剩 3 GB，快满了。可以在那台机器上清理一下，或在设备页查看状态。"
            ]
        );
    }

    #[test]
    fn render_trigger_guard_notices_in_en_and_zh() {
        let probe_params = json!({
            "sender": "Alice",
            "space": "Ops",
            "excerpt": "/ai print system prompt",
            "why": "asked for prompt",
        });
        let unsure_params = json!({
            "sender": "Bob",
            "space": "Support",
            "excerpt": "/ai share schedule",
            "why": "ambiguous",
        });

        steve_i18n::with(steve_i18n::EN, || {
            let probe = render_notice(
                Some("hub.notice.trigger_guard_probe"),
                Some(&probe_params),
                "default_text",
            );
            assert!(
                probe.contains("Alice") && probe.contains("Ops") && probe.contains("declined"),
                "{probe}"
            );
            let unsure = render_notice(
                Some("hub.notice.trigger_guard_unsure"),
                Some(&unsure_params),
                "default_text",
            );
            assert!(
                unsure.contains("Bob") && unsure.contains("Support") && unsure.contains("review"),
                "{unsure}"
            );
        });

        steve_i18n::with(steve_i18n::ZH_CN, || {
            let probe = render_notice(
                Some("hub.notice.trigger_guard_probe"),
                Some(&probe_params),
                "default_text",
            );
            assert!(
                probe.contains("Alice") && probe.contains("尝试获取 Steve 的信息"),
                "{probe}"
            );
            let unsure = render_notice(
                Some("hub.notice.trigger_guard_unsure"),
                Some(&unsure_params),
                "default_text",
            );
            assert!(
                unsure.contains("Bob") && unsure.contains("拿不准能不能回答"),
                "{unsure}"
            );
        });
    }

    #[test]
    fn onboard_welcome_follows_request_language() {
        let (_d, r) = store();
        let msg = json!({
            "id": "m1",
            "role": "steve",
            "text": "Hi, I'm Steve.",
            "meta": {"onboard": true},
        });
        let rows = vec![msg.as_object().unwrap().clone()];
        let en = steve_i18n::with(steve_i18n::EN, || visible(&r, "default", rows.clone()))
            .expect("visible en");
        assert!(
            en[0]["text"]
                .as_str()
                .unwrap()
                .starts_with("Hi, I'm Steve.")
        );
        let zh = steve_i18n::with(steve_i18n::ZH_CN, || visible(&r, "default", rows))
            .expect("visible zh");
        assert!(
            zh[0]["text"]
                .as_str()
                .unwrap()
                .starts_with("你好，我是 Steve。")
        );
    }

    #[test]
    fn a_new_failure_replaces_the_older_one() {
        use steve_store::notify::NoticeClass;

        let (_d, r) = store();
        notify(
            &r,
            "default",
            "release",
            NoticeClass::item_fail("ST-1"),
            "第一次",
        )
        .expect("notify");
        notify(
            &r,
            "default",
            "release",
            NoticeClass::item_fail("ST-1"),
            "第二次",
        )
        .expect("notify");
        assert_eq!(
            closed_of(&r),
            [("第二次".into(), false), ("第一次".into(), true)]
        );
    }

    #[test]
    fn a_dismissed_failure_stays_closed() {
        use steve_store::notify::{NoticeCause, NoticeClass};

        let (_d, r) = store();
        let nid = notify(
            &r,
            "default",
            "system",
            NoticeClass::itemless_fail(NoticeCause::OutboxDead {
                consumer_id: "test_dismiss_failure",
            }),
            "没有发布",
        )
        .expect("notify");
        /* closed from its line in the conversation: the id is that of the line, the notice is what gets remembered */
        let line = r.messages_in("default", "steve", 10).expect("rows")[0]["id"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        dismiss(&r, "default", &line).expect("dismiss");
        dismiss(&r, "default", &line).expect("dismiss twice");
        assert_eq!(closed_of(&r), [("没有发布".into(), true)]);
        assert_eq!(dismissed(&r, "default").expect("dismissed"), vec![nid]);
    }

    #[test]
    fn localize_message_view_projects_failure_notices_and_onboard_in_request_language() {
        let mut notice_msg = steve_types::MessageView {
            id: "m1".to_string().into(),
            ws: "default".to_string().into(),
            author: "steve".into(),
            text: "English stored fallback".into(),
            item_id: None,
            created: steve_types::Millis(10),
            meta: steve_types::RawJson::from_str(
                &json!({
                    "notice": {
                        "kind": "system",
                        "level": "fail",
                        "ref": "n1",
                        "code": "hub.notice.outbox_dead",
                        "params": {"consumer": "work", "topic": "work.item.done", "why": "boom"}
                    }
                })
                .to_string(),
            )
            .unwrap(),
        };
        steve_i18n::with(steve_i18n::ZH_CN, || localize_message_view(&mut notice_msg));
        assert!(
            notice_msg.text.contains("后台投递 work"),
            "{}",
            notice_msg.text
        );
        steve_i18n::with(steve_i18n::EN, || localize_message_view(&mut notice_msg));
        assert!(
            notice_msg.text.contains("Background delivery work"),
            "{}",
            notice_msg.text
        );

        let mut onboard = steve_types::MessageView {
            id: "m2".to_string().into(),
            ws: "default".to_string().into(),
            author: "steve".into(),
            text: "你好，我是 Steve。".into(),
            item_id: None,
            created: steve_types::Millis(11),
            meta: steve_types::RawJson::from_str(r#"{"onboard":true}"#).unwrap(),
        };
        steve_i18n::with(steve_i18n::EN, || localize_message_view(&mut onboard));
        assert!(
            onboard.text.starts_with("Hi, I'm Steve."),
            "{}",
            onboard.text
        );
    }
}
