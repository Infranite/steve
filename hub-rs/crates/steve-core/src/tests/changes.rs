//! Conversational configuration: drafts for bots, projects, settings and tags; apply and undo.

use crate::changes::Target;
use crate::error::msg;
use crate::repo::WS;
use crate::testkit::Kit;
use crate::tests::flows::kind_id;
use serde_json::json;

fn target(kind: &str, id: Option<&str>) -> Target {
    Target {
        kind: kind.into(),
        id: id.map(String::from),
    }
}

fn bot_catalogue(k: &Kit, models: &[&str], efforts: &[&str]) {
    let mut h = crate::harnesses::Harness::declared("claude-code", None);
    h.ready = Some(true);
    h.models = models
        .iter()
        .map(|id| crate::harnesses::HarnessModel {
            id: id.to_string(),
            name: None,
            description: None,
            efforts: None,
        })
        .collect();
    h.efforts = efforts.iter().map(|s| s.to_string()).collect();
    k.core
        .models()
        .set_harnesses(std::sync::Arc::new(move || vec![h.clone()]));
}

#[tokio::test]
async fn bot_card_apply_rechecks_current_catalogue_and_keeps_rejected_draft_retryable() {
    let k = Kit::new();
    bot_catalogue(&k, &["next-model"], &["high"]);
    k.gw.set(|_, _| Ok(r#"{"changes":[{"key":"model","value":"next-model"},{"key":"role","value":"changed"}]}"#.into()));
    let p = k
        .core
        .draft(
            WS,
            target("bot", Some("dev")),
            "换模型和职责",
            Some("usr_dev"),
        )
        .await
        .unwrap();
    let before = serde_json::to_value(k.db().bot("dev").unwrap()).unwrap();
    // A previously valid draft can become unsupported before Apply.
    bot_catalogue(&k, &["other-model"], &["high"]);
    assert!(
        k.core
            .apply(&p.id, "me", WS)
            .unwrap_err()
            .to_string()
            .contains("model")
    );
    assert_eq!(
        serde_json::to_value(k.db().bot("dev").unwrap()).unwrap(),
        before
    );
    bot_catalogue(&k, &["next-model"], &["high"]);
    k.core.apply(&p.id, "me", WS).unwrap();
    assert_eq!(
        k.db().bot("dev").unwrap().unwrap().model.as_deref(),
        Some("next-model")
    );
    k.core.undo(&p.id, "me", WS).unwrap();
    assert!(k.db().bot("dev").unwrap().unwrap().model.is_none());
}

#[tokio::test]
async fn new_bot_card_cannot_create_an_unsupported_model() {
    let k = Kit::new();
    bot_catalogue(&k, &["allowed-model"], &["high"]);
    k.gw.set(|_, _| Ok(r#"{"changes":[{"key":"model","value":"not-offered"}]}"#.into()));
    let p = k
        .core
        .draft(
            WS,
            target("bot", Some("new:Selection")),
            "创建 Bot",
            Some("usr_dev"),
        )
        .await
        .unwrap();
    let before = k.db().bots(WS).unwrap().len();
    assert!(k.core.apply(&p.id, "me", WS).is_err());
    assert_eq!(k.db().bots(WS).unwrap().len(), before);
}

#[tokio::test]
async fn bot_card_apply_accepts_canonical_effort_and_notes_preserve_stored_selection() {
    let k = Kit::new();
    bot_catalogue(&k, &["allowed-model"], &["low", "high"]);
    k.gw.set(|_, _| Ok(r#"{"changes":[{"key":"reasoning_effort","value":"high"}]}"#.into()));
    let p = k
        .core
        .draft(WS, target("bot", Some("dev")), "提高强度", Some("usr_dev"))
        .await
        .unwrap();
    // Canonical effort stays valid even when a harness only offers a subset (adapter maps it).
    bot_catalogue(&k, &["allowed-model"], &["low"]);
    k.core.apply(&p.id, "me", WS).unwrap();
    assert_eq!(
        k.db().bot("dev").unwrap().unwrap().reasoning_effort,
        steve_types::ReasoningEffort::High
    );
    k.db()
        .bot_patch(
            "dev",
            &crate::patch![model: "stored-model", reasoning_effort: "low"],
            "me",
        )
        .unwrap();
    k.gw.set(|_, _| Ok(r#"{"changes":[{"key":"role","value":"a note"}]}"#.into()));
    let note = k
        .core
        .draft(WS, target("bot", Some("dev")), "改备注", Some("usr_dev"))
        .await
        .unwrap();
    k.core.apply(&note.id, "me", WS).unwrap();
    let b = k.db().bot("dev").unwrap().unwrap();
    assert_eq!(b.model.as_deref(), Some("stored-model"));
    assert_eq!(b.reasoning_effort, steve_types::ReasoningEffort::Low);
    assert_eq!(b.role, "a note");
}

#[tokio::test]
async fn a_bot_draft_encodes_labels_and_undo_restores() {
    let k = Kit::new();
    k.gw.set(|p, _| {
        assert!(p.starts_with("You configure \"the bot \"Steve 开发\"\" in Steve"));
        assert!(p.contains("  accept_mode · 交付验收 · enum · 跟随全局|需要你验收|自动验收 · \"跟随全局\""));
        assert!(p.contains("  default_project · 默认项目 · enum · 无 · \"无\""));
        Ok(r#"{"changes":[{"key":"accept_mode","value":"自动验收"},{"key":"proactive","value":"积极"},{"key":"name","value":"Steve 开发"},{"key":"model","value":""},{"key":"bogus","value":1}]}"#.into())
    });
    let p = k
        .core
        .draft(
            WS,
            target("bot", Some("dev")),
            "以后自动验收，积极一点",
            Some("usr_dev"),
        )
        .await
        .unwrap();
    assert_eq!(p.title, "Steve 开发 Bot 的设置");
    assert_eq!(p.created_by.as_deref(), Some("usr_dev"));
    assert_eq!(p.href, "#/bots/dev");
    assert_eq!(
        p.patch,
        Some(
            json!({"accept_mode": "auto", "proactive": 2})
                .as_object()
                .unwrap()
                .clone()
        )
    );
    assert_eq!(
        serde_json::to_value(&p.changes).unwrap(),
        json!([{"label": "交付验收", "from": "跟随全局", "to": "自动验收"}, {"label": "主动程度", "from": "适中", "to": "积极"}])
    );
    let r = k.core.apply(&p.id, "me", WS).unwrap();
    assert_eq!(r, json!({"ok": true, "undo": p.id}));
    let b = k.db().bot("dev").unwrap().unwrap();
    assert_eq!((b.accept_mode.as_str(), b.proactive), ("auto", 2));
    assert_eq!(
        k.core.apply(&p.id, "me", WS).unwrap_err().to_string(),
        "这份草稿已经失效，请重新说一次"
    );
    assert_eq!(
        k.core.undo(&p.id, "me", "other").unwrap_err().to_string(),
        "这次改动已经不能撤销了"
    );
    k.core.undo(&p.id, "me", WS).unwrap();
    let b = k.db().bot("dev").unwrap().unwrap();
    assert_eq!((b.accept_mode.as_str(), b.proactive), ("inherit", 1));
    assert!(k.core.undo(&p.id, "me", WS).is_err());
}

/// A bot's long text drafted on its own: from the text the editor shows, the whole new text in the
/// patch, a short before/after on the card; the same text again drafts nothing.
#[tokio::test]
async fn a_bot_text_draft_starts_from_the_editor_and_carries_the_whole_text() {
    let k = Kit::new();
    k.gw.set(|p, _| {
        assert!(p.contains("the bot \"Steve 开发\""), "{p}");
        assert!(p.contains("  prompt · 系统提示词"), "{p}");
        assert!(p.contains("\"你是开发助手\""), "{p}");
        Ok(r#"{"changes":[{"key":"prompt","value":"你是开发助手。\n回答先给结论。"},{"key":"rules","value":"x"}]}"#.into())
    });
    let p = k
        .core
        .draft_bot_text(
            WS,
            "usr_dev",
            "dev",
            "prompt",
            Some("你是开发助手"),
            "回答先给结论",
        )
        .await
        .unwrap();
    assert_eq!(p.href, "#/bots/dev");
    assert_eq!(
        p.patch,
        Some(
            json!({"prompt": "你是开发助手。\n回答先给结论。"})
                .as_object()
                .unwrap()
                .clone()
        )
    );
    assert_eq!(p.changes.len(), 1);
    k.gw.set(|_, _| Ok(r#"{"changes":[{"key":"rules","value":"先跑测试"}]}"#.into()));
    let same = k
        .core
        .draft_bot_text(WS, "usr_dev", "dev", "rules", Some("先跑测试"), "测试先跑")
        .await
        .unwrap();
    assert!(same.changes.is_empty() && same.patch.as_ref().is_none_or(serde_json::Map::is_empty));
    assert!(
        k.core
            .draft_bot_text(WS, "usr_dev", "dev", "name", None, "x")
            .await
            .is_err()
    );
    assert!(
        k.core
            .draft_bot_text("other", "usr_dev", "dev", "rules", None, "x")
            .await
            .is_err()
    );
}

#[tokio::test]
async fn a_new_bot_is_drafted_made_and_undone() {
    let k = Kit::new();
    k.gw.set(|p, _| {
        assert!(p.starts_with("You configure \"a new bot \"验收\" (it does not exist yet"));
        assert!(!p.contains("enabled · 启用状态"), "a new bot starts enabled");
        Ok(r#"{"changes":[{"key":"role","value":"独立验收"},{"key":"perm_mode","value":"只读：只出方案，不改文件"},{"key":"reasoning_effort","value":"high"}]}"#.into())
    });
    let p = k
        .core
        .draft(
            WS,
            target("bot", Some("new:验收")),
            "加一个验收 Bot",
            Some("usr_dev"),
        )
        .await
        .unwrap();
    assert_eq!(
        (p.title.as_str(), p.href.as_str()),
        ("新建 Bot · 验收", "#/bots")
    );
    assert_eq!(
        serde_json::to_value(&p.changes).unwrap(),
        json!([
            {"label": "名字", "from": "—", "to": "验收"},
            {"label": "职责", "from": "—", "to": "独立验收"},
            {"label": "权限", "from": "—", "to": "只读：只出方案，不改文件"},
            {"label": "思考强度", "from": "—", "to": "高"}
        ])
    );
    let r = k.core.apply(&p.id, "me", WS).unwrap();
    let made = r["bot"].as_str().unwrap().to_string();
    let b = k.db().bot(&made).unwrap().unwrap();
    assert_eq!(
        (
            b.name.as_str(),
            b.role.as_str(),
            b.perm_mode.as_str(),
            b.harness.as_str()
        ),
        ("验收", "独立验收", "plan", "claude-code")
    );
    assert!(b.enabled && k.db().bot_in_workspace(&made, WS).unwrap());
    /* work it took meanwhile goes to the main bot when the bot is undone */
    let i = k.item("plan", "复核", None);
    k.db()
        .item_patch(&i, crate::patch![bot_id: made.as_str()])
        .unwrap();
    k.core.undo(&p.id, "me", WS).unwrap();
    assert!(!k.db().bots(WS).unwrap().iter().any(|x| x.id == made));
    assert_eq!(
        k.db().item(&i).unwrap().unwrap().bot_id.as_deref(),
        Some("steve")
    );
}

#[tokio::test]
async fn a_new_bot_needs_a_name_nobody_has() {
    let k = Kit::new();
    k.gw.set(|_, _| Ok(r#"{"changes":[{"key":"role","value":"写代码"}]}"#.into()));
    let e = k
        .core
        .draft(
            WS,
            target("bot", Some("new:Steve 开发")),
            "再加一个开发",
            Some("usr_dev"),
        )
        .await
        .unwrap_err();
    assert_eq!(e.to_string(), "已经有叫「Steve 开发」的 Bot，改它就行");
    let e = k
        .core
        .draft(
            WS,
            target("bot", Some("new")),
            "加一个 Bot",
            Some("usr_dev"),
        )
        .await
        .unwrap_err();
    assert_eq!(e.to_string(), "新 Bot 要有个名字");
}

#[tokio::test]
async fn a_draft_of_another_workspace_cannot_be_applied() {
    let k = Kit::new();
    k.gw.set(|_, _| Ok(r#"{"changes":[{"key":"persona","value":"热情"}]}"#.into()));
    let p = k
        .core
        .draft(WS, target("bot", Some("steve")), "热情点", Some("usr_dev"))
        .await
        .unwrap();
    assert!(k.core.apply(&p.id, "me", "other").is_err());
    assert!(
        k.core
            .draft(WS, target("bot", Some("ghost")), "x", Some("usr_dev"))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn a_project_draft() {
    let k = Kit::new();
    let pr = k
        .db()
        .project_create(WS, "Web", "旧说明", "/tmp", "git", false, None, None)
        .unwrap();
    k.gw.set(|_, _| Ok(r#"{"changes":[{"key":"default_bot","value":"Steve 开发"},{"key":"worktree","value":"开"},{"key":"description","value":"旧说明"}]}"#.into()));
    let p = k
        .core
        .draft(
            WS,
            target("project", Some(&pr.id)),
            "默认交给开发，开 worktree",
            Some("usr_dev"),
        )
        .await
        .unwrap();
    assert_eq!(p.title, "项目 Web");
    assert_eq!(
        p.patch,
        Some(
            json!({"default_bot": "dev", "worktree": true})
                .as_object()
                .unwrap()
                .clone()
        )
    );
    assert_eq!(
        serde_json::to_value(&p.changes).unwrap(),
        json!([{"label": "默认 Bot", "from": "无", "to": "Steve 开发"}, {"label": "每个事项单独开 worktree 分支", "from": "关", "to": "开"}])
    );
    k.core.apply(&p.id, "me", WS).unwrap();
    let x = k.db().project(Some(&pr.id)).unwrap().unwrap();
    assert_eq!((x.default_bot.as_deref(), x.worktree), (Some("dev"), true));
    k.core.undo(&p.id, "me", WS).unwrap();
    let x = k.db().project(Some(&pr.id)).unwrap().unwrap();
    assert_eq!((x.default_bot, x.worktree), (None, false));
}

#[tokio::test]
async fn a_settings_draft_with_the_item_prefix() {
    let k = Kit::new();
    k.gw.set(|p, _| {
        assert!(p.contains("  accDefault · 默认验收方式（值：manual=需要你验收，auto=自动验收） · enum · manual|auto · \"auto\""));
        assert!(p.contains("  item_prefix · 事项编号前缀（大写字母） · text · \"ST\""));
        Ok(r#"{"changes":[{"key":"accDefault","value":"manual"},{"key":"item_prefix","value":"ab-c1defgh"},{"key":"depsAfter","value":"随便"}]}"#.into())
    });
    let p = k
        .core
        .draft(WS, target("settings", Some("items")), "x", Some("usr_dev"))
        .await
        .unwrap();
    assert_eq!(
        p.patch,
        Some(
            json!({"accDefault": "manual", "item_prefix": "ABCDEF"})
                .as_object()
                .unwrap()
                .clone()
        )
    );
    assert_eq!(
        serde_json::to_value(&p.changes).unwrap(),
        json!([{"label": "默认验收方式", "from": "自动验收", "to": "需要你验收"}, {"label": "事项编号前缀（大写字母）", "from": "ST", "to": "ABCDEF"}])
    );
    k.core.apply(&p.id, "me", WS).unwrap();
    assert_eq!(k.db().setting(WS, "accDefault", "auto").unwrap(), "manual");
    assert_eq!(k.db().workspace(WS).unwrap().unwrap().item_prefix, "ABCDEF");
    k.core.undo(&p.id, "me", WS).unwrap();
    assert_eq!(k.db().setting(WS, "accDefault", "x").unwrap(), "auto");
    assert_eq!(k.db().workspace(WS).unwrap().unwrap().item_prefix, "ST");
}

#[tokio::test]
async fn tags_are_created_and_described_then_undone() {
    let k = Kit::new();
    let old = k.db().tag_create(WS, "财务", "domain", "钱", "你").unwrap();
    k.gw.set(|_, _| Ok(r#"{"create":[{"name":"健康","cat":"domain","description":"身体"},{"name":"坏","cat":"不存在","description":"x"},{"name":"财务","cat":"domain","description":"重复"}],"edit":[{"name":"财务","description":"钱和账"},{"name":"没有","description":"x"}]}"#.into()));
    let p = k
        .core
        .draft(WS, target("tags", None), "加个健康标签", Some("usr_dev"))
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(&p.changes).unwrap(),
        json!([{"label": "新建标签 · 领域", "from": "—", "to": "健康：身体"}, {"label": "描述 · 财务", "from": "钱", "to": "钱和账"}])
    );
    k.core.apply(&p.id, "me", WS).unwrap();
    assert!(k.db().tag_by_name(WS, "健康").unwrap().is_some());
    assert_eq!(k.db().tag(&old.id).unwrap().unwrap().description, "钱和账");
    k.core.undo(&p.id, "me", WS).unwrap();
    assert!(k.db().tag_by_name(WS, "健康").unwrap().is_none());
    assert_eq!(k.db().tag(&old.id).unwrap().unwrap().description, "钱");
}

#[tokio::test]
async fn global_requests_pick_a_target_and_fall_back_to_general() {
    let k = Kit::new();
    k.gw.set(|p, _| {
        if p.starts_with("Which Steve configuration") {
            assert!(p.contains("bot:dev — Steve 开发（开发 Steve 自己：Hub、前端、部署脚本）"));
            Err(msg("down"))
        } else {
            Ok(r#"{"changes":[]}"#.into())
        }
    });
    let p = k
        .core
        .draft(WS, target("global", None), "随便", Some("usr_dev"))
        .await
        .unwrap();
    assert_eq!(p.title, "设置 · 通用");
    assert!(p.changes.is_empty());
    assert_eq!(
        serde_json::to_value(&p).unwrap()["target"],
        json!({"kind": "settings", "id": "general"})
    );
}

#[tokio::test]
async fn deterministic_single_setting_change_skips_target_picker_and_draft_model() {
    let k = Kit::new();
    k.gw.set(|p, _| panic!("deterministic setting change must not call gateway: {p}"));

    let (ask, drafted) = k
        .core
        .config_request(WS, "飞书自动拉取的安静时段：关闭", None)
        .await
        .unwrap();
    assert!(!ask);
    assert_eq!(drafted.len(), 1);
    let proposal = drafted[0].proposal.as_ref().expect("proposal");
    assert_eq!(
        proposal["target"],
        json!({"kind": "settings", "id": "myconn"})
    );
    assert_eq!(proposal["title"], json!("设置 · 我的连接"));
    assert_eq!(proposal["href"], json!("#/settings/myconn"));
    assert_eq!(
        proposal["changes"],
        json!([{"label": "飞书自动拉取的安静时段", "from": "23:00 – 08:00", "to": "关闭"}])
    );
    let draft_id = proposal["id"].as_str().expect("proposal id");
    assert_eq!(
        proposal["patch"],
        json!({"quiet": steve_types::settings::QUIET_HOURS_OFF})
    );
    let stored_ops = k
        .core
        .store()
        .store()
        .read(|r| steve_store::base::changesets::ChangeSets(r).get(draft_id))
        .unwrap()
        .unwrap()
        .ops;
    assert_eq!(
        stored_ops,
        vec![json!({
            "op": "core.settings.patch",
            "patch": {"quiet": steve_types::settings::QUIET_HOURS_OFF}
        })]
    );
}

#[tokio::test]
async fn prose_question_negation_or_compound_setting_request_still_uses_model_picker() {
    let k = Kit::new();
    let seen = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen_cb = seen.clone();
    k.gw.set(move |p, _| {
        seen_cb.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if p.starts_with("Which Steve configuration") {
            Ok(r#"{"targets":["settings:myconn"],"ask":true}"#.into())
        } else {
            Ok(r#"{"changes":[]}"#.into())
        }
    });
    for req in [
        "现在飞书自动拉取的安静时段是几点",
        "飞书自动拉取的安静时段现在是关闭吗",
        "不要把飞书自动拉取的安静时段改成关闭",
        "字号太大了",
        "is tz UTC",
        "飞书自动拉取的安静时段=关闭，字号=大",
        "现在免打扰是几点",
    ] {
        let picked = k.core.pick_targets(WS, req, None).await.unwrap();
        assert!(picked.ask, "request must go through model picker: {req}");
    }
    assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 7);
}

#[tokio::test]
async fn a_models_draft_sets_lists_effort_and_agent_defaults_and_undoes() {
    let k = Kit::new();
    k.gw.set(|p, _| {
        assert!(p.starts_with("You configure \"Steve settings · models\" in Steve"));
        assert!(p.contains("  route.harness · 分流（"));
        assert!(p.contains("跟随 Steve（现在是 Claude Code · claude-sonnet-5-5 → claude-opus-5-5）"));
        assert!(p.contains("  route · 分流 · 模型"));
        assert!(p.contains("  route.effort · 分流 · 推理强度 · enum · 默认|低|中|高|最高 · \"默认\""));
        assert!(p.contains("  agent.claude-code · Claude Code 新会话的默认模型"));
        Ok(r#"{"changes":[{"key":"route","value":"claude-sonnet-5-5，claude-haiku-5-5"},{"key":"chat.harness","value":"Codex"},{"key":"research.effort","value":"最高"},{"key":"agent.codex","value":"gpt-6-sol"},{"key":"yolo","value":"not a model!"}]}"#.into())
    });
    let p = k
        .core
        .draft(
            WS,
            target("models", None),
            "分流用 sonnet，不行再 haiku；对话用 Codex；研究想深一点；Codex 默认 gpt-6-sol",
            Some("usr_dev"),
        )
        .await
        .unwrap();
    assert_eq!(
        (p.title.as_str(), p.href.as_str()),
        ("设置 · 模型", "#/settings/models")
    );
    assert_eq!(
        serde_json::to_value(&p.changes).unwrap(),
        json!([
            {"label": "分流 · 由谁来做", "from": "Claude Code · claude-haiku-5-5 → claude-sonnet-5-5", "to": "Claude Code · claude-sonnet-5-5 → claude-haiku-5-5"},
            {"label": "对话回答 · 由谁来做", "from": "跟随 Steve", "to": "Codex · 默认模型"},
            {"label": "就地研究 · 由谁来做", "from": "跟随 Steve", "to": "Claude Code · 默认模型 · 推理最高"},
            {"label": "Codex 新会话默认模型", "from": "默认", "to": "gpt-6-sol"},
        ])
    );
    k.core
        .store()
        .store()
        .write::<_, steve_store::StoreError>(|w| {
            steve_store::UserRows(w).insert(
                "usr_ws_owner",
                WS,
                "sub_models_draft_owner",
                "ModelsDraftOwner",
                "member",
                1,
            )?;
            steve_store::Members::new(w).add(WS, "usr_ws_owner", "owner", 1)?;
            Ok(())
        })
        .unwrap();
    k.core.apply(&p.id, "usr_ws_owner", WS).unwrap();
    let m = k.core.models();
    assert_eq!(
        m.for_purpose(WS, "route").models,
        ["claude-sonnet-5-5", "claude-haiku-5-5"]
    );
    assert_eq!(m.for_purpose(WS, "chat").harness, "codex");
    let r = m.for_purpose(WS, "research");
    assert_eq!(r.effort, Some(steve_types::ReasoningEffort::Max));
    assert_eq!(
        r.models,
        ["claude-sonnet-5-5", "claude-opus-5-5"],
        "Steve's models"
    );
    assert_eq!(m.agent_model(WS, "codex").as_deref(), Some("gpt-6-sol"));
    k.core.undo(&p.id, "usr_ws_owner", WS).unwrap();
    assert_eq!(
        m.for_purpose(WS, "route").models,
        ["claude-haiku-5-5", "claude-sonnet-5-5"]
    );
    assert_eq!(m.for_purpose(WS, "chat").harness, "claude-code");
    assert_eq!(m.for_purpose(WS, "research").effort, None);
    assert!(m.custom(WS, "research").is_none());
    assert_eq!(m.agent_model(WS, "codex"), None);
    let n =
        steve_store::core_fixture::work::audit_count(k.db().store(), &["settings.models"], None);
    assert_eq!(n, 2, "apply and undo are both audited");
}

#[tokio::test]
async fn tags_are_renamed_moved_and_removed_only_when_unused_then_undone() {
    let k = Kit::new();
    let ui = k.db().tag_create(WS, "UI", "domain", "界面", "你").unwrap();
    k.db()
        .tag_create(WS, "旧", "topic", "不用了", "你")
        .unwrap();
    let used = k.db().tag_create(WS, "在用", "domain", "", "你").unwrap();
    let item = k.item("run", "x", None);
    // every item keeps exactly one category tag next to the others
    k.db()
        .set_item_tags(&item, &[used.id.clone(), kind_id(&k, "feat")])
        .unwrap();
    k.gw.set(|_, _| {
        Ok(r#"{"edit":[{"name":"UI","newName":"前端","cat":"topic"},{"name":"在用","newName":"旧"}],"remove":["旧","在用","没有"]}"#.into())
    });
    let p = k
        .core
        .draft(
            WS,
            target("tags", None),
            "UI 改名前端放到主题里，删掉旧的和在用的",
            Some("usr_dev"),
        )
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(&p.changes).unwrap(),
        json!([
            {"label": "改名 · UI", "from": "UI", "to": "前端"},
            {"label": "分类 · UI", "from": "领域", "to": "主题"},
            {"label": "删除标签", "from": "旧", "to": "—"},
            {"label": "删除 · 在用", "from": "在用", "to": "（没有删：还有 1 处在用，可以在标签页合并到别的标签）"}
        ]),
        "a rename onto an existing name is left out; a tag in use is not removed"
    );
    k.core.apply(&p.id, "me", WS).unwrap();
    let t = k.db().tag(&ui.id).unwrap().unwrap();
    assert_eq!((t.name.as_str(), t.cat.as_str()), ("前端", "topic"));
    assert!(k.db().tag_by_name(WS, "旧").unwrap().is_none());
    assert!(k.db().tag(&used.id).unwrap().is_some());
    k.core.undo(&p.id, "me", WS).unwrap();
    let t = k.db().tag(&ui.id).unwrap().unwrap();
    assert_eq!((t.name.as_str(), t.cat.as_str()), ("UI", "domain"));
    let back = k.db().tag_by_name(WS, "旧").unwrap().unwrap();
    assert_eq!(
        (back.cat.as_str(), back.description.as_str()),
        ("topic", "不用了")
    );
}

#[tokio::test]
async fn a_bot_is_switched_off_and_a_project_archived() {
    let k = Kit::new();
    let pr = k
        .db()
        .project_create(WS, "Web", "", "/tmp", "git", false, None, None)
        .unwrap();
    k.gw.set(|p, _| {
        if p.contains("the bot") {
            assert!(p.contains("  enabled · 启用状态 · enum · 启用|停用 · \"启用\""));
            Ok(r#"{"changes":[{"key":"enabled","value":"停用"}]}"#.into())
        } else {
            assert!(p.contains("  archived · 状态（归档后不再出现在项目列表和分派选项里） · enum · 使用中|已归档 · \"使用中\""));
            Ok(r#"{"changes":[{"key":"archived","value":"已归档"}]}"#.into())
        }
    });
    let b = k
        .core
        .draft(
            WS,
            target("bot", Some("dev")),
            "停用开发 Bot",
            Some("usr_dev"),
        )
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(&b.changes).unwrap(),
        json!([{"label": "启用状态", "from": "启用", "to": "停用"}])
    );
    k.core.apply(&b.id, "me", WS).unwrap();
    assert!(!k.db().bot("dev").unwrap().unwrap().enabled);
    let p = k
        .core
        .draft(
            WS,
            target("project", Some(&pr.id)),
            "归档 Web",
            Some("usr_dev"),
        )
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(&p.changes).unwrap(),
        json!([{"label": "状态", "from": "使用中", "to": "已归档"}])
    );
    k.core.apply(&p.id, "me", WS).unwrap();
    assert!(k.db().project(Some(&pr.id)).unwrap().unwrap().archived);
    k.core.undo(&p.id, "me", WS).unwrap();
    assert!(!k.db().project(Some(&pr.id)).unwrap().unwrap().archived);
    /* the main bot has no switch */
    let (_, _, now) = k
        .core
        .describe(WS, &target("bot", Some("steve")), None)
        .unwrap();
    assert!(!now.iter().any(|(l, _)| l == "启用状态"));
}

#[tokio::test]
async fn describe_shows_settings_as_the_user_sees_them() {
    let k = Kit::new();
    let (title, href, now) = k
        .core
        .describe(WS, &target("settings", Some("items")), None)
        .unwrap();
    assert_eq!(
        (title.as_str(), href.as_str()),
        ("设置 · 事项与验收", "#/settings/items")
    );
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
    assert!(
        k.core
            .describe(WS, &target("settings", Some("nope")), None)
            .is_err()
    );
}

/// An undo puts back only the fields that still hold what the change wrote; one edited since is
/// kept, and named in the answer (no 409).
#[tokio::test]
async fn an_undo_keeps_a_field_changed_since() {
    let k = Kit::new();
    k.gw.set(|_, _| {
        Ok(r#"{"changes":[{"key":"accept_mode","value":"自动验收"},{"key":"proactive","value":"积极"}]}"#.into())
    });
    let p = k
        .core
        .draft(
            WS,
            target("bot", Some("dev")),
            "以后自动验收，积极一点",
            Some("usr_dev"),
        )
        .await
        .unwrap();
    k.core.apply(&p.id, "me", WS).unwrap();
    // you set the acceptance by hand afterwards
    let mut m = serde_json::Map::new();
    m.insert("accept_mode".into(), json!("manual"));
    k.db().bot_patch("dev", &m, "me").unwrap();
    let r = k.core.undo(&p.id, "me", WS).unwrap();
    assert_eq!(r["kept"], json!(["交付验收"]));
    let b = k.db().bot("dev").unwrap().unwrap();
    assert_eq!((b.accept_mode.as_str(), b.proactive), ("manual", 1));

    // settings: the same
    k.gw.set(|_, _| {
        Ok(r#"{"changes":[{"key":"depsAfter","value":"提醒我开始"},{"key":"archDays","value":"7"}]}"#.into())
    });
    let p = k
        .core
        .draft(WS, target("settings", Some("items")), "x", Some("usr_dev"))
        .await
        .unwrap();
    k.core.apply(&p.id, "me", WS).unwrap();
    let mut m = serde_json::Map::new();
    m.insert("archDays".into(), json!("90"));
    k.db().settings_set(WS, &m, "me").unwrap();
    let r = k.core.undo(&p.id, "me", WS).unwrap();
    assert_eq!(r["kept"].as_array().map(Vec::len), Some(1));
    assert_eq!(k.db().setting(WS, "archDays", "x").unwrap(), "90");
    assert_eq!(k.db().setting(WS, "depsAfter", "x").unwrap(), "自动开始");
}

#[tokio::test]
async fn bot_card_apply_uses_the_target_node_instead_of_a_different_nodes_offer() {
    let k = Kit::new();
    bot_catalogue(&k, &["next-model"], &["high"]);
    k.gw.set(|_, _| Ok(r#"{"changes":[{"key":"model","value":"next-model"}]}"#.into()));
    let p = k
        .core
        .draft(WS, target("bot", Some("dev")), "换模型", Some("usr_dev"))
        .await
        .unwrap();
    let mut target = crate::harnesses::Harness::declared("claude-code", None);
    target.ready = Some(true);
    target.models.clear();
    k.core
        .models()
        .set_bot_harnesses(std::sync::Arc::new(move |bot| {
            assert_eq!(bot, Some("dev"));
            vec![target.clone()]
        }));
    let before = k.db().bot("dev").unwrap().unwrap().model;
    assert!(
        k.core
            .apply(&p.id, "me", WS)
            .unwrap_err()
            .to_string()
            .contains("model")
    );
    assert_eq!(k.db().bot("dev").unwrap().unwrap().model, before);
    let hs = k.core.models().harnesses();
    k.core
        .models()
        .set_bot_harnesses(std::sync::Arc::new(move |_| hs.clone()));
    k.core.apply(&p.id, "me", WS).unwrap();
    assert_eq!(
        k.db().bot("dev").unwrap().unwrap().model.as_deref(),
        Some("next-model")
    );
}

#[tokio::test]
async fn core_drafts_and_undos_survive_hub_restart() {
    let k = Kit::new();
    k.gw.set(|_, _| Ok(r#"{"changes":[{"key":"accept_mode","value":"自动验收"}]}"#.into()));
    let p = k
        .core
        .draft(WS, target("bot", Some("dev")), "自动验收", Some("usr_dev"))
        .await
        .unwrap();
    // Restart before apply: draft is persisted in SQLite `changesets`.
    let after_restart = k.reopened();
    after_restart.apply(&p.id, "me", WS).unwrap();
    assert_eq!(k.db().bot("dev").unwrap().unwrap().accept_mode, "auto");
    // Restart again before undo: undo still works across process restarts.
    let after_second_restart = k.reopened();
    after_second_restart.undo(&p.id, "me", WS).unwrap();
    assert_eq!(k.db().bot("dev").unwrap().unwrap().accept_mode, "inherit");
}

#[tokio::test]
async fn away_hours_conversational_config_is_scoped_to_speaker_with_undo() {
    let k = Kit::new();
    k.gw.set(|p, _| panic!("deterministic setting change must not call gateway: {p}"));

    let store = k.db().store();
    let alice = store
        .users()
        .create("sub-alice", "Alice", None, "owner")
        .unwrap();
    let bob = store
        .users()
        .create("sub-bob", "Bob", None, "member")
        .unwrap();

    // Missing caller identity cannot draft/persist a personal setting.
    let anon_err = k
        .core
        .config_request(WS, "离开期间汇报：8 小时", None)
        .await
        .unwrap_err();
    assert_eq!(
        anon_err.to_string(),
        steve_i18n::t!("core.settings.member_only_self")
    );
    assert_eq!(k.db().member_away_hours(WS, &alice).unwrap(), None);
    assert!(!k.db().settings_all(WS).unwrap().contains_key("awayH"));

    // Alice changes her own threshold -> auto-applied only for Alice; Bob remains on default "4".
    let (ask, drafted_alice) = k
        .core
        .config_request(WS, "离开期间汇报：8 小时", Some(&alice))
        .await
        .unwrap();
    assert!(!ask);
    assert_eq!(drafted_alice.len(), 1);
    let proposal_alice = drafted_alice[0].proposal.as_ref().expect("alice proposal");
    let alice_id = proposal_alice["id"].as_str().unwrap().to_string();
    let applied = k
        .core
        .config_auto_apply(WS, Some(&alice), &drafted_alice)
        .await;
    assert_eq!(applied.applied, vec![alice_id.clone()]);
    assert!(applied.refused.is_empty());
    assert_eq!(
        k.db().member_away_hours(WS, &alice).unwrap().as_deref(),
        Some("8")
    );
    assert_eq!(k.db().member_away_hours(WS, &bob).unwrap(), None);
    assert!(!k.db().settings_all(WS).unwrap().contains_key("awayH"));

    let (_, _, alice_desc) = k
        .core
        .describe(WS, &target("settings", Some("general")), Some(&alice))
        .unwrap();
    let (_, _, bob_desc) = k
        .core
        .describe(WS, &target("settings", Some("general")), Some(&bob))
        .unwrap();
    assert!(alice_desc.contains(&("离开期间汇报".into(), "8 小时".into())));
    assert!(bob_desc.contains(&("离开期间汇报".into(), "4 小时".into())));

    // Bob sets his own threshold -> does not affect Alice.
    let (_, drafted_bob) = k
        .core
        .config_request(WS, "离开期间汇报：2 小时", Some(&bob))
        .await
        .unwrap();
    let bob_id = drafted_bob[0].proposal.as_ref().unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let bob_applied = k.core.config_auto_apply(WS, Some(&bob), &drafted_bob).await;
    assert_eq!(bob_applied.applied, vec![bob_id]);
    assert!(bob_applied.refused.is_empty());
    assert_eq!(
        k.db().member_away_hours(WS, &alice).unwrap().as_deref(),
        Some("8")
    );
    assert_eq!(
        k.db().member_away_hours(WS, &bob).unwrap().as_deref(),
        Some("2")
    );

    // Bob cannot undo Alice's personal setting card.
    let cross_undo = k.core.undo(&alice_id, &bob, WS).unwrap_err();
    assert!(
        cross_undo
            .to_string()
            .contains(&steve_i18n::t!("core.settings.member_only_self")),
        "{cross_undo}"
    );
    assert_eq!(
        k.db().member_away_hours(WS, &alice).unwrap().as_deref(),
        Some("8")
    );

    // Alice undoes her own card -> restores Alice to "4", Bob stays "2".
    k.core.undo(&alice_id, &alice, WS).unwrap();
    assert_eq!(
        k.db().member_away_hours(WS, &alice).unwrap().as_deref(),
        Some("4")
    );
    assert_eq!(
        k.db().member_away_hours(WS, &bob).unwrap().as_deref(),
        Some("2")
    );
}

#[tokio::test]
async fn away_hours_draft_rejects_blank_speaker() {
    let k = Kit::new();
    k.gw.set(|p, _| panic!("deterministic setting change must not call gateway: {p}"));

    for blank in ["", "   ", "\t\n"] {
        let err = k
            .core
            .config_request(WS, "离开期间汇报：8 小时", Some(blank))
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            steve_i18n::t!("core.settings.member_only_self")
        );
    }
}

#[tokio::test]
async fn away_hours_apply_rejects_draft_without_user_id() {
    let k = Kit::new();
    let store = k.db().store();
    let alice = store
        .users()
        .create("sub-alice", "Alice", None, "member")
        .unwrap();
    store
        .write(|w| {
            steve_store::MemberSettings(w).set_away_hours(WS, &alice, "2", steve_store::now())
        })
        .unwrap();

    for op in [
        json!({ "op": "core.settings.patch", "patch": { "awayH": "8" } }),
        json!({ "op": "core.settings.patch", "user_id": "", "patch": { "awayH": "8" } }),
        json!({ "op": "core.settings.patch", "user_id": "   ", "patch": { "awayH": "8" } }),
    ] {
        let cs = store
            .write(|w| {
                steve_store::base::changesets::ChangeSets(w).create(
                    WS,
                    &steve_store::base::changesets::NewChangeset {
                        target_type: "settings".into(),
                        target_id: Some("general".into()),
                        title: "设置 · 通用".into(),
                        href: "#/settings/general".into(),
                        ops: vec![op],
                        origin: "me".into(),
                        created_by: alice.clone(),
                        ..Default::default()
                    },
                )
            })
            .unwrap();
        let err = k.core.apply(&cs.id, &alice, WS).unwrap_err();
        assert!(
            err.to_string()
                .contains(&steve_i18n::t!("core.settings.member_only_self")),
            "{err}"
        );
        assert_eq!(
            k.db().member_away_hours(WS, &alice).unwrap().as_deref(),
            Some("2"),
            "missing/blank user_id draft must not modify clicker's away_hours"
        );
    }
}

#[tokio::test]
async fn away_hours_undo_rejects_legacy_record_without_member_owner() {
    let k = Kit::new();
    let store = k.db().store();
    let alice = store
        .users()
        .create("sub-alice", "Alice", None, "member")
        .unwrap();
    store
        .write(|w| {
            steve_store::MemberSettings(w).set_away_hours(WS, &alice, "2", steve_store::now())
        })
        .unwrap();

    let legacy_op = json!({ "op": "core.settings.patch", "patch": { "awayH": "2" } });
    let legacy_before = json!({
        "op": legacy_op,
        "before": {
            "before": { "awayH": "8" },
            "after": { "awayH": "2" }
        }
    });
    let cs = store
        .write(|w| {
            let mut sets = steve_store::base::changesets::ChangeSets(w);
            let cs = sets.create(
                WS,
                &steve_store::base::changesets::NewChangeset {
                    target_type: "settings".into(),
                    target_id: Some("general".into()),
                    title: "设置 · 通用".into(),
                    href: "#/settings/general".into(),
                    ops: vec![legacy_op],
                    origin: "me".into(),
                    created_by: "me".into(),
                    ..Default::default()
                },
            )?;
            let applied = sets.mark_applied(&cs, &[legacy_before])?;
            assert!(applied);
            Ok::<_, steve_store::StoreError>(cs)
        })
        .unwrap();

    let err = k.core.undo(&cs.id, &alice, WS).unwrap_err();
    assert!(
        err.to_string()
            .contains(&steve_i18n::t!("core.settings.member_only_self")),
        "{err}"
    );
    assert_eq!(
        k.db().member_away_hours(WS, &alice).unwrap().as_deref(),
        Some("2"),
        "pre-migration applied undo without member_user/user_id must not alter member away_hours"
    );
}

#[tokio::test]
async fn retired_reduce_motion_setting_is_omitted_and_rejected() {
    let k = Kit::new();
    let (title, href, now) = k
        .core
        .describe(WS, &target("settings", Some("look")), None)
        .unwrap();
    assert_eq!(
        (title.as_str(), href.as_str()),
        ("设置 · 外观", "#/settings/look")
    );
    assert!(
        now.is_empty(),
        "look category has no server settings: {now:?}"
    );

    k.gw.set(|p, _| {
        if p.starts_with("Which Steve configuration") {
            assert!(!p.contains("settings:look"));
            Ok(r#"{"targets":["settings:general"],"ask":false}"#.into())
        } else {
            Ok(r#"{"changes":[{"key":"reduceMotion","value":"开"}]}"#.into())
        }
    });
    let (_, drafted) = k
        .core
        .config_request(WS, "打开减弱动态效果", None)
        .await
        .unwrap();
    assert_eq!(drafted.len(), 1);
    assert!(
        drafted[0].proposal.is_none(),
        "retired reduceMotion must not produce a proposal: {drafted:?}"
    );

    // Direct core.settings.patch apply is also rejected fail-closed for retired `reduceMotion`
    // and stats-owned `stats.timezone`.
    let mut reg = steve_modules::Registry::default();
    k.core.register_change_ops(&mut reg);
    let modules = steve_modules::Modules::new(k.db().store().clone(), k.core.module_gateway(), reg);
    let caller = steve_modules::Caller {
        ws: WS.into(),
        me: "me".into(),
    };
    let prepared = steve_modules::changes::Prepared {
        target_id: Some("look".into()),
        revision: None,
        title: "Patch settings".into(),
        href: String::new(),
        subject: String::new(),
        fields: vec![],
        ops: vec![],
        free_text: None,
        context: json!(null),
    };
    for bad_patch in [
        json!({ "reduceMotion": "开" }),
        json!({ "stats.timezone": "UTC" }),
    ] {
        let plan = steve_modules::changes::Plan {
            ops: vec![json!({
                "op": "core.settings.patch",
                "patch": bad_patch,
            })],
            changes: vec![],
        };
        let proposal = steve_modules::changes::store_plan_with_request(
            &modules,
            &caller,
            "settings",
            &prepared,
            plan,
            steve_modules::changes::Origin::default(),
            "patch",
        )
        .unwrap();
        let err = steve_modules::changes::apply(&modules, &caller, &proposal.id).unwrap_err();
        assert!(
            matches!(err, steve_modules::ApiError::Rule(_)),
            "expected Rule error for {bad_patch}, got {err:?}"
        );
    }
    let all = k.db().settings_all(WS).unwrap();
    assert!(!all.contains_key("reduceMotion"));
    assert!(!all.contains_key("stats.timezone"));
}

#[test]
fn core_bot_patch_main_model_requires_instance_admin() {
    use steve_store::base::changesets::{ChangeSets, NewChangeset};
    use steve_types::ReasoningEffort;

    let k = Kit::new();
    k.core
        .store()
        .store()
        .write::<_, steve_store::StoreError>(|w| {
            steve_store::UserRows(w).insert(
                "usr_member",
                WS,
                "sub_member",
                "MemberChanges",
                "member",
                1,
            )?;
            steve_store::UserRows(w).insert(
                "usr_ws_owner",
                WS,
                "sub_ws_owner",
                "WsOwnerChanges",
                "member",
                2,
            )?;
            steve_store::Members::new(w).add(WS, "usr_ws_owner", "owner", 2)?;
            steve_store::UserRows(w).insert(
                "usr_admin",
                WS,
                "sub_admin",
                "AdminChanges",
                "owner",
                3,
            )?;
            Ok(())
        })
        .unwrap();

    let mut claude = crate::harnesses::Harness::declared("claude-code", None);
    claude.ready = Some(true);
    claude.models = vec![
        crate::harnesses::HarnessModel {
            id: "claude-opus-5-5".into(),
            name: None,
            description: None,
            efforts: None,
        },
        crate::harnesses::HarnessModel {
            id: "claude-sonnet-5-5".into(),
            name: None,
            description: None,
            efforts: None,
        },
    ];
    claude.efforts = vec!["default".into(), "low".into(), "high".into()];
    let mut codex = crate::harnesses::Harness::declared("codex", None);
    codex.ready = Some(true);
    codex.models = vec![crate::harnesses::HarnessModel {
        id: "gpt-5.4".into(),
        name: None,
        description: None,
        efforts: None,
    }];
    codex.efforts = vec!["default".into(), "high".into()];
    let hs = vec![claude, codex];
    k.core
        .models()
        .set_harnesses(std::sync::Arc::new(move || hs.clone()));

    k.db()
        .bot_patch(
            "steve",
            &crate::patch![
                harness: "claude-code",
                model: "claude-opus-5-5",
                reasoning_effort: "low",
                fallback_surfaces: Vec::<serde_json::Value>::new(),
                persona: "沉稳清晰"
            ],
            "usr_admin",
        )
        .unwrap();

    let seed_draft = |bot_id: &str, patch: serde_json::Value| -> String {
        k.core
            .store()
            .store()
            .write::<_, steve_store::StoreError>(|w| {
                Ok(ChangeSets(w)
                    .create(
                        WS,
                        &NewChangeset {
                            target_type: "bot".into(),
                            target_id: Some(bot_id.into()),
                            target_revision: None,
                            title: format!("{bot_id} config draft"),
                            href: format!("#/bots/{bot_id}"),
                            changes: vec![],
                            ops: vec![json!({
                                "op": "core.bot.patch",
                                "id": bot_id,
                                "patch": patch,
                            })],
                            origin: "steve".into(),
                            request: "test".into(),
                            basis: "test".into(),
                            created_by: "steve".into(),
                        },
                    )?
                    .id)
            })
            .unwrap()
    };

    let status_of = |id: &str| -> String {
        k.core
            .store()
            .store()
            .read(|r| ChangeSets(r).get(id))
            .unwrap()
            .unwrap()
            .status
    };

    let before_steve = k.db().bot("steve").unwrap().unwrap();

    // 1. All 4 model fields + mixed model/non-model patch on main bot `steve` fail 403 on apply
    // for both instance member and workspace owner, leaving draft status and steve untouched.
    for patch in [
        json!({ "harness": "codex", "model": "gpt-5.4" }),
        json!({ "model": "claude-sonnet-5-5" }),
        json!({ "reasoning_effort": "high" }),
        json!({ "fallback_surfaces": [{ "harness": "codex", "model": "gpt-5.4" }] }),
        json!({ "harness": "codex", "model": "gpt-5.4", "persona": "简洁严谨" }),
    ] {
        let cs_id = seed_draft("steve", patch);
        for actor in ["usr_member", "usr_ws_owner"] {
            let err = k.core.apply(&cs_id, actor, WS).unwrap_err();
            assert!(
                matches!(err, crate::CoreError::Module(ref api) if api.status() == 403),
                "non-admin {actor} apply on main bot model draft must return 403, got {err:?}"
            );
            assert_eq!(status_of(&cs_id), "draft");
            let cur_steve = k.db().bot("steve").unwrap().unwrap();
            assert_eq!(cur_steve.harness, before_steve.harness);
            assert_eq!(cur_steve.model, before_steve.model);
            assert_eq!(cur_steve.reasoning_effort, before_steve.reasoning_effort);
            assert_eq!(cur_steve.revision, before_steve.revision);
            assert_eq!(cur_steve.persona, before_steve.persona);
        }
    }

    // 2. Admin applies steve model draft; non-admin cannot undo it; admin can undo it cleanly.
    let model_cs = seed_draft("steve", json!({ "model": "claude-sonnet-5-5" }));
    k.core.apply(&model_cs, "usr_admin", WS).unwrap();
    assert_eq!(status_of(&model_cs), "applied");
    assert_eq!(
        k.db().bot("steve").unwrap().unwrap().model.as_deref(),
        Some("claude-sonnet-5-5")
    );
    for actor in ["usr_member", "usr_ws_owner"] {
        let err = k.core.undo(&model_cs, actor, WS).unwrap_err();
        assert!(
            matches!(err, crate::CoreError::Module(ref api) if api.status() == 403),
            "non-admin {actor} undo on main bot model draft must return 403, got {err:?}"
        );
        assert_eq!(status_of(&model_cs), "applied");
        assert_eq!(
            k.db().bot("steve").unwrap().unwrap().model.as_deref(),
            Some("claude-sonnet-5-5")
        );
    }
    k.core.undo(&model_cs, "usr_admin", WS).unwrap();
    assert_eq!(status_of(&model_cs), "undone");
    assert_eq!(
        k.db().bot("steve").unwrap().unwrap().model.as_deref(),
        Some("claude-opus-5-5")
    );

    // 3. Even if the patched model field was overwritten so `still_ours` yields an empty writeback,
    // non-admin undo STILL refuses with 403 and keeps status `applied`.
    let overwritten_cs = seed_draft("steve", json!({ "reasoning_effort": "high" }));
    k.core.apply(&overwritten_cs, "usr_admin", WS).unwrap();
    assert_eq!(
        k.db().bot("steve").unwrap().unwrap().reasoning_effort,
        ReasoningEffort::High
    );
    k.db()
        .bot_patch(
            "steve",
            &crate::patch![reasoning_effort: "low"],
            "usr_admin",
        )
        .unwrap();
    for actor in ["usr_member", "usr_ws_owner"] {
        let err = k.core.undo(&overwritten_cs, actor, WS).unwrap_err();
        assert!(
            matches!(err, crate::CoreError::Module(ref api) if api.status() == 403),
            "non-admin {actor} undo on overwritten main bot model draft must return 403, got {err:?}"
        );
        assert_eq!(status_of(&overwritten_cs), "applied");
    }
    k.core.undo(&overwritten_cs, "usr_admin", WS).unwrap();
    assert_eq!(status_of(&overwritten_cs), "undone");

    // 4. Non-model field (`persona`) on main bot `steve` remains editable/undoable by member.
    let persona_cs = seed_draft("steve", json!({ "persona": "温和简洁" }));
    k.core.apply(&persona_cs, "usr_member", WS).unwrap();
    assert_eq!(status_of(&persona_cs), "applied");
    assert_eq!(k.db().bot("steve").unwrap().unwrap().persona, "温和简洁");
    k.core.undo(&persona_cs, "usr_member", WS).unwrap();
    assert_eq!(status_of(&persona_cs), "undone");
    assert_eq!(k.db().bot("steve").unwrap().unwrap().persona, "沉稳清晰");

    // 5. Non-main bot (`dev`) model drafts remain apply/undoable by member.
    let dev_cs = seed_draft("dev", json!({ "harness": "codex", "model": "gpt-5.4" }));
    k.core.apply(&dev_cs, "usr_member", WS).unwrap();
    assert_eq!(status_of(&dev_cs), "applied");
    assert_eq!(k.db().bot("dev").unwrap().unwrap().harness, "codex");
    k.core.undo(&dev_cs, "usr_member", WS).unwrap();
    assert_eq!(status_of(&dev_cs), "undone");
    assert_eq!(k.db().bot("dev").unwrap().unwrap().harness, "claude-code");
}

#[test]
fn models_draft_apply_and_undo_require_workspace_owner() {
    use steve_store::base::changesets::{ChangeSets, NewChangeset};

    let k = Kit::new();
    k.core
        .store()
        .store()
        .write::<_, steve_store::StoreError>(|w| {
            steve_store::UserRows(w).insert(
                "usr_member",
                WS,
                "sub_models_member",
                "ModelsMember",
                "member",
                1,
            )?;
            steve_store::UserRows(w).insert(
                "usr_admin_member",
                WS,
                "sub_models_admin_member",
                "ModelsAdminMember",
                "owner",
                2,
            )?;
            steve_store::Members::new(w).add(WS, "usr_admin_member", "member", 2)?;
            steve_store::UserRows(w).insert(
                "usr_ws_owner",
                WS,
                "sub_models_ws_owner",
                "ModelsWsOwner",
                "member",
                3,
            )?;
            steve_store::Members::new(w).add(WS, "usr_ws_owner", "owner", 3)?;
            Ok(())
        })
        .unwrap();

    let seed_models_draft = |patch: serde_json::Value| -> String {
        k.core
            .store()
            .store()
            .write::<_, steve_store::StoreError>(|w| {
                Ok(ChangeSets(w)
                    .create(
                        WS,
                        &NewChangeset {
                            target_type: "models".into(),
                            target_id: None,
                            target_revision: None,
                            title: "设置 · 模型".into(),
                            href: "#/settings/models".into(),
                            changes: vec![],
                            ops: vec![json!({
                                "op": "core.models.patch",
                                "patch": patch,
                            })],
                            origin: "steve".into(),
                            request: "test".into(),
                            basis: "test".into(),
                            created_by: "usr_ws_owner".into(),
                        },
                    )?
                    .id)
            })
            .unwrap()
    };
    let status_of = |id: &str| -> String {
        k.core
            .store()
            .store()
            .read(|r| ChangeSets(r).get(id))
            .unwrap()
            .unwrap()
            .status
    };

    let draft_id = seed_models_draft(json!({
        "models.route": { "harness": "codex", "models": ["gpt-6-sol"], "effort": "high" },
        "models.agent.codex": "gpt-6-sol",
    }));

    // 1. Plain member and instance-admin-who-is-ws-member are both refused on apply.
    for actor in ["usr_member", "usr_admin_member"] {
        let err = k.core.apply(&draft_id, actor, WS).unwrap_err();
        assert!(
            matches!(err, crate::CoreError::Module(ref api) if api.status() == 403),
            "{actor} apply models draft must return 403, got {err:?}"
        );
        assert_eq!(status_of(&draft_id), "draft");
        assert_eq!(k.core.models().agent_model(WS, "codex"), None);
    }

    // 2. Workspace owner (even with users.role = member) applies cleanly.
    k.core.apply(&draft_id, "usr_ws_owner", WS).unwrap();
    assert_eq!(status_of(&draft_id), "applied");
    assert_eq!(k.core.models().for_purpose(WS, "route").harness, "codex");
    assert_eq!(
        k.core.models().agent_model(WS, "codex").as_deref(),
        Some("gpt-6-sol")
    );

    // 3. Plain member and non-ws-owner admin are refused on undo.
    for actor in ["usr_member", "usr_admin_member"] {
        let err = k.core.undo(&draft_id, actor, WS).unwrap_err();
        assert!(
            matches!(err, crate::CoreError::Module(ref api) if api.status() == 403),
            "{actor} undo models draft must return 403, got {err:?}"
        );
        assert_eq!(status_of(&draft_id), "applied");
    }

    // 4. Even after workspace owner overwrites the patched keys (`still_ours` empty),
    //    non-ws-owner undo still returns 403 and keeps status `applied`.
    k.core
        .models()
        .write(
            WS,
            &serde_json::from_value(json!({
                "models.route": { "harness": "claude-code", "models": ["claude-opus-5-5"], "effort": "low" },
                "models.agent.codex": "gpt-7",
            }))
            .unwrap(),
            "usr_ws_owner",
            "settings.models",
        )
        .unwrap();
    for actor in ["usr_member", "usr_admin_member"] {
        let err = k.core.undo(&draft_id, actor, WS).unwrap_err();
        assert!(
            matches!(err, crate::CoreError::Module(ref api) if api.status() == 403),
            "{actor} undo overwritten models draft must return 403, got {err:?}"
        );
        assert_eq!(status_of(&draft_id), "applied");
    }

    // 5. Workspace owner can undo cleanly.
    k.core.undo(&draft_id, "usr_ws_owner", WS).unwrap();
    assert_eq!(status_of(&draft_id), "undone");
}

#[tokio::test]
async fn shared_workspace_settings_draft_apply_and_undo_require_workspace_owner() {
    use steve_store::base::changesets::{ChangeSets, NewChangeset};

    let k = Kit::new();
    k.core
        .store()
        .store()
        .write::<_, steve_store::StoreError>(|w| {
            steve_store::UserRows(w).insert(
                "usr_member",
                WS,
                "sub_a5_member",
                "A5Member",
                "member",
                1,
            )?;
            steve_store::Members::new(w).add(WS, "usr_member", "member", 1)?;
            steve_store::UserRows(w).insert(
                "usr_admin_member",
                WS,
                "sub_a5_admin_member",
                "A5AdminMember",
                "owner",
                2,
            )?;
            steve_store::Members::new(w).add(WS, "usr_admin_member", "member", 2)?;
            steve_store::UserRows(w).insert(
                "usr_ws_owner",
                WS,
                "sub_a5_ws_owner",
                "A5WsOwner",
                "member",
                3,
            )?;
            steve_store::Members::new(w).add(WS, "usr_ws_owner", "owner", 3)?;
            Ok(())
        })
        .unwrap();

    let seed_settings_draft = |patch: serde_json::Value| -> String {
        k.core
            .store()
            .store()
            .write::<_, steve_store::StoreError>(|w| {
                Ok(ChangeSets(w)
                    .create(
                        WS,
                        &NewChangeset {
                            target_type: "settings".into(),
                            target_id: Some("general".into()),
                            target_revision: None,
                            title: "设置 · 工作空间开关".into(),
                            href: "#/settings/general".into(),
                            changes: vec![],
                            ops: vec![json!({
                                "op": "core.settings.patch",
                                "patch": patch,
                            })],
                            origin: "steve".into(),
                            request: "test".into(),
                            basis: "test".into(),
                            created_by: "usr_ws_owner".into(),
                        },
                    )?
                    .id)
            })
            .unwrap()
    };
    let status_of = |id: &str| -> String {
        k.core
            .store()
            .store()
            .read(|r| ChangeSets(r).get(id))
            .unwrap()
            .unwrap()
            .status
    };

    for (key, initial, next_val, overwrite_val) in [
        (
            steve_types::settings::QUIET_HOURS_KEY,
            steve_types::settings::QUIET_HOURS_DEFAULT,
            "22:00 – 09:00",
            steve_types::settings::QUIET_HOURS_OFF,
        ),
        ("noExecutor", "ask", "steve", "ask"),
    ] {
        let mut init_map = serde_json::Map::new();
        init_map.insert(key.into(), json!(initial));
        k.db().settings_set(WS, &init_map, "usr_ws_owner").unwrap();

        let draft_id = seed_settings_draft(json!({ key: next_val }));

        // 1. Plain member & non-ws-owner instance admin cannot apply shared setting draft.
        for actor in ["usr_member", "usr_admin_member"] {
            let err = k.core.apply(&draft_id, actor, WS).unwrap_err();
            assert!(
                matches!(err, crate::CoreError::Module(ref api) if api.status() == 403),
                "{actor} apply {key} draft must return 403, got {err:?}"
            );
            assert_eq!(status_of(&draft_id), "draft");
            assert_eq!(k.db().setting(WS, key, initial).unwrap(), initial);
        }

        // 2. Workspace owner applies cleanly.
        k.core.apply(&draft_id, "usr_ws_owner", WS).unwrap();
        assert_eq!(status_of(&draft_id), "applied");
        assert_eq!(k.db().setting(WS, key, initial).unwrap(), next_val);

        // 3. Non-ws-owners cannot undo applied draft.
        for actor in ["usr_member", "usr_admin_member"] {
            let err = k.core.undo(&draft_id, actor, WS).unwrap_err();
            assert!(
                matches!(err, crate::CoreError::Module(ref api) if api.status() == 403),
                "{actor} undo {key} draft must return 403, got {err:?}"
            );
            assert_eq!(status_of(&draft_id), "applied");
        }

        // 4. Even after overwrite (`still_ours` empty), non-ws-owner undo still fails with 403.
        let mut overwrite_map = serde_json::Map::new();
        overwrite_map.insert(key.into(), json!(overwrite_val));
        k.db()
            .settings_set(WS, &overwrite_map, "usr_ws_owner")
            .unwrap();
        for actor in ["usr_member", "usr_admin_member"] {
            let err = k.core.undo(&draft_id, actor, WS).unwrap_err();
            assert!(
                matches!(err, crate::CoreError::Module(ref api) if api.status() == 403),
                "{actor} undo overwritten {key} draft must return 403, got {err:?}"
            );
            assert_eq!(status_of(&draft_id), "applied");
        }

        // 5. Workspace owner can undo cleanly.
        k.core.undo(&draft_id, "usr_ws_owner", WS).unwrap();
        assert_eq!(status_of(&draft_id), "undone");
    }

    // 6. Auto-apply on `quiet` refuses non-ws-owner member and applies for workspace owner.
    let quiet_before = k.db().setting(WS, "quiet", "23:00 – 08:00").unwrap();
    k.gw.set(|p, _| {
        if p.starts_with("Which Steve configuration") {
            Ok(r#"{"targets":["settings:myconn"]}"#.into())
        } else {
            assert!(
                p.contains("Steve settings · myconn"),
                "unexpected prompt: {p}"
            );
            Ok(r#"{"changes":[{"key":"quiet","value":"22:00 – 09:00"}]}"#.into())
        }
    });
    let (_, ds_member) = k
        .core
        .config_request(WS, "免打扰改成 22 点到 9 点", Some("usr_member"))
        .await
        .unwrap();
    let applied_member = k
        .core
        .config_auto_apply(WS, Some("usr_member"), &ds_member)
        .await;
    assert!(
        applied_member.applied.is_empty(),
        "non-owner quiet draft must not auto-apply: {applied_member:?}"
    );
    assert_eq!(applied_member.refused.len(), 1);
    assert_eq!(
        applied_member.refused[0].reason,
        steve_i18n::t!("core.settings.owner_only")
    );
    assert_eq!(
        k.db().setting(WS, "quiet", "23:00 – 08:00").unwrap(),
        quiet_before
    );

    let (_, ds_owner) = k
        .core
        .config_request(WS, "免打扰改成 22 点到 9 点", Some("usr_ws_owner"))
        .await
        .unwrap();
    let applied_owner = k
        .core
        .config_auto_apply(WS, Some("usr_ws_owner"), &ds_owner)
        .await;
    assert_eq!(
        applied_owner.applied.len(),
        1,
        "ws owner quiet draft must auto-apply"
    );
    assert!(applied_owner.refused.is_empty());
    assert_eq!(
        k.db().setting(WS, "quiet", "23:00 – 08:00").unwrap(),
        "22:00 – 09:00"
    );
}

#[tokio::test]
async fn retired_lang_and_home_settings_are_omitted_and_rejected() {
    let k = Kit::new();
    k.core
        .store()
        .store()
        .write::<_, steve_store::StoreError>(|w| {
            steve_store::UserRows(w).insert(
                "usr_ws_owner",
                WS,
                "sub_ws_owner",
                "WsOwnerRetiredSettings",
                "member",
                1,
            )?;
            steve_store::Members::new(w).add(WS, "usr_ws_owner", "owner", 1)?;
            Ok(())
        })
        .unwrap();
    let (title, href, now) = k
        .core
        .describe(WS, &target("settings", Some("general")), None)
        .unwrap();
    assert_eq!(
        (title.as_str(), href.as_str()),
        ("设置 · 通用", "#/settings/general")
    );
    assert_eq!(
        now,
        vec![("离开期间汇报".to_string(), "4 小时".to_string())]
    );

    // Deterministic matching must not accept retired `lang` or `home` keys; model-returned retired
    // keys are dropped while valid `awayH` is still drafted, applied, and undone.
    k.gw.set(|p, _| {
        if p.starts_with("Which Steve configuration") {
            assert!(!p.contains("语言、启动页"));
            Ok(r#"{"targets":["settings:general"],"ask":false}"#.into())
        } else {
            assert!(!p.contains("\n  lang ") && !p.contains("\n  home "));
            Ok(
                r#"{"changes":[{"key":"lang","value":"English"},{"key":"home","value":"事项"}]}"#
                    .into(),
            )
        }
    });
    let (_, drafted) = k.core.config_request(WS, "home=事项", None).await.unwrap();
    assert_eq!(drafted.len(), 1);
    assert!(
        drafted[0].proposal.is_none(),
        "retired-only setting draft must emit no proposal: {drafted:?}"
    );

    k.gw.set(|_, _| {
        Ok(
            r#"{"changes":[{"key":"lang","value":"English"},{"key":"home","value":"事项"},{"key":"awayH","value":"8"}]}"#
                .into(),
        )
    });
    let p = k
        .core
        .draft(
            WS,
            target("settings", Some("general")),
            "改通用设置",
            Some("usr_ws_owner"),
        )
        .await
        .unwrap();
    assert_eq!(
        p.patch,
        Some(json!({ "awayH": "8" }).as_object().unwrap().clone())
    );
    k.core.apply(&p.id, "usr_ws_owner", WS).unwrap();
    assert_eq!(
        k.db()
            .member_away_hours(WS, "usr_ws_owner")
            .unwrap()
            .as_deref(),
        Some("8")
    );
    let all = k.db().settings_all(WS).unwrap();
    assert!(!all.contains_key("lang") && !all.contains_key("home"));
    k.core.undo(&p.id, "usr_ws_owner", WS).unwrap();
    assert_eq!(
        k.db()
            .member_away_hours(WS, "usr_ws_owner")
            .unwrap()
            .as_deref(),
        Some("4")
    );
}
