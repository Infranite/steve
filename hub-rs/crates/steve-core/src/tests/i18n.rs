//! Text the Hub shows in the request's language: English under `Accept-Language: en`, the same Chinese
//! as before otherwise (the other tests run in zh-CN).

use crate::changes::Target;
use crate::repo::WS;
use crate::testkit::Kit;
use serde_json::json;

async fn en<R>(f: impl FnOnce() -> R) -> R {
    steve_i18n::scope(steve_i18n::EN, async { f() }).await
}

fn target(kind: &str, id: Option<&str>) -> Target {
    Target {
        kind: kind.into(),
        id: id.map(String::from),
    }
}

#[tokio::test]
async fn describe_in_english() {
    let k = Kit::new();
    let (title, _, now) = en(|| {
        k.core
            .describe(WS, &target("settings", Some("items")), None)
            .unwrap()
    })
    .await;
    assert_eq!(title, "Settings · Items and acceptance");
    assert_eq!(
        now,
        [
            ("When no Bot can take work", "Ask me"),
            ("Default acceptance", "Accepted automatically"),
            ("When prerequisites finish", "Start automatically"),
            ("Auto-handoff on quota exhaustion", "On"),
            ("Quota recovery wait threshold", "10 minutes"),
            ("Archive automatically after finishing", "30 days"),
            ("Item number prefix", "ST"),
        ]
        .map(|(a, b)| (a.to_string(), b.to_string()))
    );
    let e = en(|| {
        k.core
            .describe(WS, &target("nope", None), None)
            .unwrap_err()
    })
    .await;
    assert_eq!(e.to_string(), "No such setting");
    // the same in zh-CN, as before
    let (title, _, now) = k
        .core
        .describe(WS, &target("settings", Some("items")), None)
        .unwrap();
    assert_eq!(title, "设置 · 事项与验收");
    assert_eq!(
        now,
        [
            ("无人可接时", "问我"),
            ("默认验收方式", "自动验收"),
            ("前置完成后", "自动开始"),
            ("额度不足自动交接", "开"),
            ("额度恢复等待阈值", "10 分钟"),
            ("完成后自动归档", "30 天"),
            ("事项编号前缀", "ST"),
        ]
        .map(|(a, b)| (a.to_string(), b.to_string()))
    );
    // Non-default values of the quota handoff settings translate cleanly in both locales.
    let mut overrides = serde_json::Map::new();
    overrides.insert("quotaAutoHandoff".into(), json!("off"));
    overrides.insert("quotaWaitMinutes".into(), json!("0"));
    k.db().settings_set(WS, &overrides, "me").unwrap();
    let (_, _, en_over) = en(|| {
        k.core
            .describe(WS, &target("settings", Some("items")), None)
            .unwrap()
    })
    .await;
    assert!(en_over.contains(&("Auto-handoff on quota exhaustion".into(), "Off".into())));
    assert!(en_over.contains(&("Quota recovery wait threshold".into(), "Don't wait".into())));
    let (_, _, zh_over) = k
        .core
        .describe(WS, &target("settings", Some("items")), None)
        .unwrap();
    assert!(zh_over.contains(&("额度不足自动交接".into(), "关".into())));
    assert!(zh_over.contains(&("额度恢复等待阈值".into(), "不等待".into())));

    // Feishu auto-fetch quiet hours live under myconn and link to #/settings/myconn; notify is removed.
    let (myconn_en_title, myconn_en_href, myconn_en_now) = en(|| {
        k.core
            .describe(WS, &target("settings", Some("myconn")), None)
            .unwrap()
    })
    .await;
    assert_eq!(myconn_en_title, "Settings · My connections");
    assert_eq!(myconn_en_href, "#/settings/myconn");
    assert_eq!(
        myconn_en_now,
        [(
            "Quiet hours for Feishu auto-fetch".to_string(),
            "23:00 – 08:00".to_string()
        )]
    );
    let (myconn_zh_title, myconn_zh_href, myconn_zh_now) = k
        .core
        .describe(WS, &target("settings", Some("myconn")), None)
        .unwrap();
    assert_eq!(myconn_zh_title, "设置 · 我的连接");
    assert_eq!(myconn_zh_href, "#/settings/myconn");
    assert_eq!(
        myconn_zh_now,
        [(
            "飞书自动拉取的安静时段".to_string(),
            "23:00 – 08:00".to_string()
        )]
    );
    assert_eq!(
        en(|| k
            .core
            .describe(WS, &target("settings", Some("notify")), None)
            .unwrap_err())
        .await
        .to_string(),
        "No such settings category"
    );
    assert_eq!(
        k.core
            .describe(WS, &target("settings", Some("notify")), None)
            .unwrap_err()
            .to_string(),
        "没有这类设置"
    );
}

#[tokio::test]
async fn errors_and_labels_in_english() {
    en(|| {
        assert_eq!(
            crate::cycle::closed_msg(),
            "This item has ended; start a new cycle if you need to"
        );
        assert_eq!(
            crate::models::validate(
                &json!({"purposes": {"nope": null}}),
                &crate::harnesses::builtin()
            )
            .unwrap_err(),
            "No such purpose: nope"
        );
        assert_eq!(crate::models::purpose_label("route"), "Routing");
    })
    .await;
    assert_eq!(
        crate::cycle::closed_msg(),
        "这个事项已经结束了，需要时先新建周期"
    );
    assert_eq!(crate::models::purpose_label("route"), "分流");
}

/// A start failure follows the active request's locale on its fail card and timeline line.
#[tokio::test]
async fn a_start_failure_follows_the_request_locale() {
    let k = Kit::new();
    let p = k
        .db()
        .project_create(
            WS,
            "Gone",
            "",
            "/nonexistent/steve-test",
            "dir",
            false,
            None,
            None,
        )
        .unwrap();
    let i = en(|| {
        k.core
            .create_item(crate::CreateItem {
                ws: WS.into(),
                goal: "g".into(),
                title: "x".into(),
                project: Some(Some(p.id)),
                ..crate::CreateItem::test_me("", "", "")
            })
            .unwrap()
    })
    .await;
    let s = k.db().sessions_of_item(&i.id).unwrap().pop().unwrap();
    en(|| {
        k.core
            .workspace_failed(
                &s.id,
                crate::WorkspaceFailure::DirMissing("/nonexistent/steve-test"),
            )
            .unwrap()
    })
    .await;
    let why = "开不了会话：项目目录不存在：/nonexistent/steve-test";
    assert_eq!(k.open_fails(&i.id), vec![why]);
    let tl: Vec<String> = k
        .db()
        .timeline(&i.id)
        .unwrap()
        .into_iter()
        .map(|t| t.text)
        .collect();
    assert!(tl.iter().any(|t| t == why), "{tl:?}");
}
