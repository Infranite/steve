//! An approved release decision records what became of it, and the item never reads as done while the release
//! has not landed: one test per way it can go wrong (ST-11, 2026-11-01: a rebase conflict left the card at
//! "approved" while nothing was released).

use crate::git::tests::{branch_with, g, repo};
use crate::patch;
use crate::repo::{Release, WS};
use crate::testkit::Kit;
use serde_json::{Value, json};

/// A project whose release script waits for `$STEVE_HOME/go`, then copies `$STEVE_HOME/result.json` (if any)
/// to `releases/last.json` and exits — like ops/release.sh for a web-only release or a failure before restart.
fn project(k: &Kit, path: &std::path::Path) -> String {
    let script = k.home().join("release.sh");
    std::fs::write(
        &script,
        super::fake_release_script("mkdir -p \"$STEVE_HOME/releases\"\n[ -f \"$STEVE_HOME/result.json\" ] && cp \"$STEVE_HOME/result.json\" \"$STEVE_HOME/releases/last.json\"\nexit 0\n"),
    )
    .unwrap();
    let rel = Release {
        kind: "script".into(),
        cmd: script.to_string_lossy().into(),
    };
    k.db()
        .project_create(
            WS,
            "R",
            "",
            &path.to_string_lossy(),
            "git",
            true,
            None,
            Some(&rel),
        )
        .unwrap()
        .id
}

/// An item waiting on a release approval for `branch` (cwd as given, or none so the rebase is skipped).
fn asking(k: &Kit, p: &str, branch: &str, cwd: Option<&str>) -> (String, String, String) {
    let i = k.item("wait", "收尾", Some(p));
    k.db()
        .item_patch(&i, patch![branch: branch, cwd: cwd])
        .unwrap();
    let s = k.session(&i, "idle");
    let d = release_decision(k, &i, &s, branch);
    (i, s, d)
}

fn operation(k: &Kit, decision: &str) -> String {
    k.db()
        .store()
        .items()
        .operations_with(crate::cycle::OP_RELEASE, "running")
        .unwrap()
        .into_iter()
        .find(|op| op.effect_id.as_deref() == Some(decision))
        .unwrap()
        .id
}

fn release_decision(k: &Kit, i: &str, s: &str, branch: &str) -> String {
    k.release_decision(i, Some(s), branch)
}

fn result(k: &Kit, d: &str) -> Value {
    // The outcome, item and failure card are written under the same core lock, in that
    // order. Wait for the entire update, not just the first observable database write.
    k.core.tx().db().decision(d).unwrap().unwrap().result
}

fn fail_notices(k: &Kit) -> Vec<String> {
    steve_store::notify::list_recent(k.db().store(), WS, 100)
        .unwrap()
        .into_iter()
        .filter(|n| n.level == "fail")
        .map(|n| n.text)
        .collect()
}

#[test]
fn a_rebase_conflict_records_not_released_and_keeps_the_item_open() {
    let k = Kit::new();
    let _ng = k.wire_node_git();
    let r = repo(k.home());
    let p = project(&k, &r);
    let i0 = k.item("wait", "收尾", Some(&p));
    let (name, wt) = branch_with(&r, &k.core.config().worktrees, &i0, "a.txt", "mine\n");
    std::fs::write(r.join("a.txt"), "theirs\n").unwrap();
    g(&r, &["commit", "-qam", "main a"]);
    k.db()
        .item_patch(
            &i0,
            patch![cwd: wt.to_string_lossy().to_string(), branch: name.as_str()],
        )
        .unwrap();
    let s = k.session(&i0, "idle");
    let d = release_decision(&k, &i0, &s, &name);
    k.core.resolve(&d, "yes", "", "me").unwrap();
    steve_runtime::testkit::eventually_blocking(
        "The Node rebase conflict settles as not_released.",
        || result(&k, &d)["outcome"] == "not_released",
    );
    assert_eq!(
        result(&k, &d),
        json!({"approved": true, "text": "", "outcome": "not_released", "reason": "rebase 到 main 有冲突（a.txt）"})
    );
    assert_ne!(k.phase(&i0), "closed");
    /* 批准发布 first, then why it did not happen */
    let tl = k.timeline_texts(&i0);
    let n = tl.len();
    assert_eq!(tl[n - 2], format!("批准发布 {name}"));
    assert!(tl[n - 1].starts_with("rebase 到 main 有冲突"));
    let notices = steve_store::notify::list_recent(k.db().store(), WS, 100)
        .unwrap()
        .into_iter()
        .filter(|n| n.level == "fail")
        .collect::<Vec<_>>();
    assert_eq!(notices.len(), 1);
    assert_eq!(
        notices[0].text,
        "The release was approved but did not go out: rebase 到 main 有冲突（a.txt）; 已交回给它处理"
    );
    assert_eq!(
        notices[0].code.as_deref(),
        Some("hub.notice.not_released_then")
    );
    assert_eq!(
        notices[0].params.as_ref(),
        Some(&json!({"reason": "rebase 到 main 有冲突（a.txt）", "then": "已交回给它处理"}))
    );
    assert!(k.core.tx().st.releasing.is_none());

    /* the agent fixes it and asks again: the second approval gets its own outcome, the first stays */
    g(&wt, &["rebase", "-X", "theirs", "main"]);
    let d2 = release_decision(&k, &i0, &s, &name);
    k.core.resolve(&d2, "yes", "", "me").unwrap();
    steve_runtime::testkit::eventually_blocking(
        "The second approval rebases cleanly and starts releasing.",
        || result(&k, &d2)["outcome"] == "releasing",
    );
    assert_eq!(result(&k, &d)["outcome"], "not_released");
    std::fs::write(
        k.home().join("result.json"),
        json!({"ok": true, "kind": "web", "version": "v9", "item": i0, "operation": operation(&k, &d2)}).to_string(),
    )
    .unwrap();
    std::fs::write(k.home().join("go"), "").unwrap();
    steve_runtime::testkit::eventually_blocking(
        "The release operation finishes with a released outcome.",
        || result(&k, &d2)["outcome"] == "released",
    );
    assert_eq!(result(&k, &d2)["version"], "v9");
    assert_eq!(result(&k, &d)["outcome"], "not_released");
    // released while the item was still being worked on (nothing delivered or accepted yet): the
    // release is recorded as an attempt of the cycle, it does not finish the item (ST-23)
    assert_ne!(k.phase(&i0), "closed");
    let ops = k.db().store().items().operations(&i0, 1).unwrap();
    assert!(
        ops.iter()
            .any(|o| o.kind == "release" && o.status == "succeeded" && !o.required)
    );
}

#[test]
fn a_dirty_worktree_records_not_released() {
    let k = Kit::new();
    let _ng = k.wire_node_git();
    let r = repo(k.home());
    let p = project(&k, &r);
    let i = k.item("wait", "收尾", Some(&p));
    let (name, wt) = branch_with(&r, &k.core.config().worktrees, &i, "b.txt", "b\n");
    std::fs::write(wt.join("b.txt"), "changed\n").unwrap();
    k.db()
        .item_patch(
            &i,
            patch![cwd: wt.to_string_lossy().to_string(), branch: name.as_str()],
        )
        .unwrap();
    let s = k.session(&i, "idle");
    let d = release_decision(&k, &i, &s, &name);
    k.core.resolve(&d, "yes", "", "me").unwrap();
    steve_runtime::testkit::eventually_blocking(
        "The dirty worktree rebase refusal settles as not_released.",
        || result(&k, &d)["outcome"] == "not_released",
    );
    let res = result(&k, &d);
    assert_eq!(res["outcome"], "not_released");
    assert!(
        res["reason"]
            .as_str()
            .unwrap()
            .starts_with("工作区有未提交的改动（")
    );
    assert_ne!(k.phase(&i), "closed");
}

#[test]
fn a_failing_rebase_records_not_released() {
    let k = Kit::new();
    let p = project(&k, k.home());
    /* cwd exists but is no git worktree: the rebase errors */
    let plain = k.home().join("plain");
    std::fs::create_dir_all(&plain).unwrap();
    let (i, _, d) = asking(&k, &p, "steve/x", Some(&plain.to_string_lossy()));
    k.core.resolve(&d, "yes", "", "me").unwrap();
    let res = result(&k, &d);
    assert_eq!(res["outcome"], "not_released");
    assert!(
        res["reason"]
            .as_str()
            .unwrap()
            .starts_with("rebase 到 main 失败（")
    );
    assert_ne!(k.item_label(&i), "done");
}

#[test]
fn a_missing_script_records_not_released_with_a_fail_card() {
    let k = Kit::new();
    let rel = Release {
        kind: "script".into(),
        cmd: "/nonexistent/release.sh".into(),
    };
    let p = k
        .db()
        .project_create(
            WS,
            "R",
            "",
            &k.home().to_string_lossy(),
            "dir",
            false,
            None,
            Some(&rel),
        )
        .unwrap()
        .id;
    let (i, _, d) = asking(&k, &p, "steve/x", None);
    k.core.resolve(&d, "yes", "", "me").unwrap();
    assert_eq!(
        result(&k, &d),
        json!({"approved": true, "text": "", "outcome": "not_released", "reason": "发布脚本不存在（/nonexistent/release.sh）"})
    );
    let status = k.item_label(&i);
    assert_eq!(status, "wait");
    assert_eq!(k.open_kinds(&i), vec!["fail"]);
}

#[test]
fn a_release_while_another_runs_is_not_released_and_a_failed_script_reopens() {
    let k = Kit::new();
    let p = project(&k, k.home());
    let (a, _, da) = asking(&k, &p, "steve/a", None);
    k.core.resolve(&da, "yes", "", "me").unwrap();
    assert_eq!(result(&k, &da)["outcome"], "releasing");
    assert!(
        result(&k, &da)["log"]
            .as_str()
            .unwrap()
            .contains("release-")
    );

    let (_, _, db) = asking(&k, &p, "steve/b", None);
    k.core.resolve(&db, "yes", "", "me").unwrap();
    assert_eq!(result(&k, &db)["outcome"], "not_released");
    assert_eq!(
        result(&k, &db)["reason"],
        format!("另一个发布（{a}）正在进行")
    );
    assert_eq!(
        result(&k, &da)["outcome"],
        "releasing",
        "the running one is untouched"
    );

    /* the build fails before any restart: last.json says so and the script exits */
    std::fs::write(
        k.home().join("result.json"),
        json!({"ok": false, "kind": "hub", "version": "v2", "prev": "v1", "item": a, "operation": operation(&k, &da), "error": "构建失败"}).to_string(),
    )
    .unwrap();
    std::fs::write(k.home().join("go"), "").unwrap();
    // result() waits until the outcome, item and card update has released the core lock.
    steve_runtime::testkit::eventually_blocking(
        "The failed release reopens the item for human action.",
        || result(&k, &da)["outcome"] == "failed" && k.item_label(&a) == "wait",
    );
    let res = result(&k, &da);
    assert_eq!(res["reason"], "构建失败");
    assert_eq!(res["note"], "已回到 v1");
    assert_eq!(res["version"], "v2");
    let status = k.item_label(&a);
    assert_eq!(status, "wait");
    assert_eq!(k.open_fails(&a), vec!["发布 v2 失败，已回到 v1：构建失败"]);
    /* noted once on the timeline (it used to be written twice) */
    let notes = k.timeline_texts(&a);
    assert_eq!(
        notes
            .iter()
            .filter(|t| *t == "发布 v2 失败，已回到 v1：构建失败")
            .count(),
        1
    );
}

#[test]
fn a_script_that_ends_without_a_result_fails_the_release() {
    let k = Kit::new();
    let p = project(&k, k.home());
    let (i, _, d) = asking(&k, &p, "steve/x", None);
    k.core.resolve(&d, "yes", "", "me").unwrap();
    std::fs::write(k.home().join("go"), "").unwrap();
    steve_runtime::testkit::eventually_blocking(
        "The release operation records the script failure.",
        || result(&k, &d)["outcome"] == "failed",
    );
    assert_eq!(result(&k, &d)["reason"], "发布脚本没有报告结果就退出了");
    let status = k.item_label(&i);
    assert_ne!(status, "done");

    assert_eq!(k.open_kinds(&i), vec!["fail"]);
    assert!(fail_notices(&k)[0].starts_with("发布脚本没有报告结果就退出了"));
}

#[test]
fn hub_released_but_web_failed_is_not_done() {
    let k = Kit::new();
    let p = project(&k, k.home());
    let (i, _, d) = asking(&k, &p, "steve/x", None);
    k.core.resolve(&d, "yes", "", "me").unwrap();
    /* the Hub restarted (a new process): the result arrives through last.json alone */
    k.core.tx().st.releasing = None;
    std::fs::create_dir_all(k.home().join("releases")).unwrap();
    std::fs::write(
        k.home().join("releases/last.json"),
        json!({"ok": false, "kind": "hub+web", "version": "v3", "prev": "v2", "web_prev": "w2", "hub_ok": true, "web_ok": false, "item": i, "operation": operation(&k, &d), "error": "前端构建失败"}).to_string(),
    )
    .unwrap();
    k.core.report_release().unwrap();
    let res = result(&k, &d);
    assert_eq!(res["outcome"], "failed");
    assert_eq!(
        (res["hub_ok"].clone(), res["web_ok"].clone()),
        (json!(true), json!(false))
    );
    assert_eq!(res["note"], "Hub 已是新版本，前端仍是 w2");
    let status = k.item_label(&i);
    assert_ne!(status, "done");

    assert_eq!(
        k.open_fails(&i),
        vec!["发布Hub 和前端 v3 失败，Hub 已是新版本，前端仍是 w2：前端构建失败"]
    );
    std::fs::write(k.home().join("go"), "").unwrap();
}

#[test]
fn a_health_check_rollback_after_restart_fails_the_release() {
    let k = Kit::new();
    let p = project(&k, k.home());
    let (i, _, d) = asking(&k, &p, "steve/x", None);
    k.core.resolve(&d, "yes", "", "me").unwrap();
    k.core.tx().st.releasing = None;
    std::fs::create_dir_all(k.home().join("releases")).unwrap();
    /* still pending while the script holds the release lock: nothing is reported yet */
    let last = k.home().join("releases/last.json");
    let mut lock = hold_release_lock(&k);
    std::fs::write(
        &last,
        json!({"ok": false, "pending": true, "item": i, "operation": operation(&k, &d)})
            .to_string(),
    )
    .unwrap();
    k.core.report_release().unwrap();
    assert_eq!(result(&k, &d)["outcome"], "releasing");
    std::fs::write(
        &last,
        json!({"ok": false, "kind": "hub", "version": "v4", "prev": "v3", "item": i, "operation": operation(&k, &d), "error": "新版本启动后健康检查没有通过"}).to_string(),
    )
    .unwrap();
    k.core.report_release().unwrap();
    assert_eq!(result(&k, &d)["outcome"], "failed");
    assert_eq!(result(&k, &d)["reason"], "新版本启动后健康检查没有通过");
    assert_ne!(k.item_label(&i), "done");
    let _ = lock.kill();
    let _ = lock.wait();
    std::fs::write(k.home().join("go"), "").unwrap();
}

#[test]
fn a_degraded_release_says_it_stayed_and_is_not_handed_back() {
    let k = Kit::new();
    let p = project(&k, k.home());
    let (i, _, d) = asking(&k, &p, "steve/x", None);
    k.core.resolve(&d, "yes", "", "me").unwrap();
    k.core.tx().st.releasing = None;
    std::fs::create_dir_all(k.home().join("releases")).unwrap();
    std::fs::write(
        k.home().join("releases/last.json"),
        json!({"ok": false, "degraded": true, "kind": "hub", "version": "v4", "prev": "v3", "item": i, "operation": operation(&k, &d),
               "error": "新版本健康检查没有通过；数据库已被新版本迁移，……没有切回 v3，新版本保留（降级运行）"}).to_string(),
    )
    .unwrap();
    k.core.report_release().unwrap();
    let r = result(&k, &d);
    assert_eq!(
        (r["outcome"].as_str(), r["degraded"].as_bool()),
        (Some("failed"), Some(true))
    );
    let notice = fail_notices(&k).pop().unwrap();
    assert!(
        notice.contains("没有回滚") && !notice.contains("已回到"),
        "{notice}"
    );
}

#[test]
fn a_rollback_result_is_noted_on_the_item_without_reopening_it() {
    let k = Kit::new();
    let i = k.item("done", "完成", None);
    std::fs::create_dir_all(k.home().join("releases")).unwrap();
    let note = |k: &Kit| {
        k.db()
            .timeline(&i)
            .unwrap()
            .into_iter()
            .map(|t| t.text)
            .collect::<Vec<_>>()
    };
    let file = k.home().join("releases/rollback.json");
    std::fs::write(
        &file,
        json!({"ok": false, "version": "v3", "prev": "v4", "item": i,
        "error": "不能回滚到 v3：它只认识到 schema v25，数据库（v26）需要至少 v26；当前版本保留"})
        .to_string(),
    )
    .unwrap();
    k.core.report_release().unwrap();
    assert!(
        note(&k)
            .iter()
            .any(|t| t.starts_with("回滚到 v3 没有成功：不能回滚")),
        "{:?}",
        note(&k)
    );
    assert!(
        fail_notices(&k)
            .iter()
            .any(|n| n.contains("回滚到 v3 没有成功"))
    );
    assert_eq!(k.item_label(&i), "done", "the item is not reopened");
    std::fs::write(
        &file,
        json!({"ok": true, "version": "v3", "prev": "v4", "item": i}).to_string(),
    )
    .unwrap();
    k.core.report_release().unwrap();
    assert!(
        note(&k).iter().any(|t| t == "已回滚到 v3（之前是 v4）"),
        "{:?}",
        note(&k)
    );
    assert_eq!(k.item_label(&i), "done");
    let n = note(&k).len();
    k.core.report_release().unwrap();
    assert_eq!(note(&k).len(), n, "reported once");
    assert!(
        !k.home().join("releases/last.json").exists(),
        "last.json untouched: a rollback is reported from rollback.json"
    );
}

/// Hold `releases/.release.lock` the way ops/release.sh does (`zsystem flock`) until killed.
/// Keep the lock across exec so the Child PID owns the wait too, with no orphan sleep or pipes.
fn hold_release_lock(k: &Kit) -> steve_runtime::testkit::ProcessGuard {
    let rel = k.home().join("releases");
    std::fs::create_dir_all(&rel).unwrap();
    let lock = rel.join(".release.lock");
    let child = steve_runtime::testkit::process::Command::new("/bin/zsh")
        .arg("-c")
        .arg(format!(
            "zmodload zsh/system; touch '{0}'; zsystem flock -e -t 0 '{0}' && exec sleep 60",
            lock.display()
        ))
        .spawn()
        .unwrap();
    steve_runtime::testkit::eventually_blocking(
        "The release worker has acquired the release lock.",
        || crate::release::lock_holder(&lock).is_some(),
    );
    child
}

/// After a restart last.json still says pending, but no script holds the lock: it will never report — its
/// result is unknown (not a failure), and you are asked to check.
#[test]
fn a_pending_release_whose_script_is_gone_fails_after_a_restart() {
    let k = Kit::new();
    let p = project(&k, k.home());
    let (i, _, d) = asking(&k, &p, "steve/x", None);
    k.core.resolve(&d, "yes", "", "me").unwrap();
    k.core.tx().st.releasing = None;
    let last = k.home().join("releases/last.json");
    let pending = json!({"ok": false, "pending": true, "kind": "hub", "version": "v5", "prev": "v4", "item": i, "operation": operation(&k, &d), "error": "发布进行中", "log": "/tmp/r.log", "at": crate::util::now() / 1000});
    /* the script is still running (it holds the lock): wait */
    let mut lock = hold_release_lock(&k);
    std::fs::write(&last, pending.to_string()).unwrap();
    k.core.report_release().unwrap();
    assert_eq!(result(&k, &d)["outcome"], "releasing");
    /* it died without a result */
    lock.kill().unwrap();
    lock.wait().unwrap();
    assert!(crate::release::lock_holder(&k.home().join("releases/.release.lock")).is_none());
    k.core.report_release().unwrap();
    // nobody knows what is live: not a failure but a result to check, never retried by itself
    let res = result(&k, &d);
    assert_eq!(res["outcome"], "unknown");
    assert_eq!(res["reason"], "发布脚本没有报告结果就退出了");
    let status = k.item_label(&i);
    assert_ne!(status, "done");

    let why =
        "发布 v5 失败：发布脚本没有报告结果就退出了，不确定现在是哪个版本；请看发布日志 /tmp/r.log";
    assert_eq!(
        k.open_fails(&i),
        vec![format!(
            "{why}。请核对线上版本：已经上线，还是需要重新发布？"
        )]
    );
    assert_eq!(fail_notices(&k), vec![why]);
    let ops = k.db().store().items().operations(&i, 1).unwrap();
    assert!(
        ops.iter()
            .any(|o| o.kind == "release" && o.status == "unknown")
    );
    let r: Value = serde_json::from_str(&std::fs::read_to_string(&last).unwrap()).unwrap();
    assert_eq!(
        (r["reported"].clone(), r["pending"].clone()),
        (json!(true), json!(false))
    );
    /* reported once */
    k.core.report_release().unwrap();
    assert_eq!(fail_notices(&k).len(), 1);
    std::fs::write(k.home().join("go"), "").unwrap();
}

/// A pending result older than 30 minutes is given up on even if something still holds the lock.
#[test]
fn a_pending_release_times_out_after_30_minutes() {
    let k = Kit::new();
    let p = project(&k, k.home());
    let (i, _, d) = asking(&k, &p, "steve/x", None);
    k.core.resolve(&d, "yes", "", "me").unwrap();
    k.core.tx().st.releasing = None;
    let mut lock = hold_release_lock(&k);
    let at = crate::util::now() / 1000 - 31 * 60;
    std::fs::write(
        k.home().join("releases/last.json"),
        json!({"ok": false, "pending": true, "version": "v6", "item": i, "operation": operation(&k, &d), "at": at}).to_string(),
    )
    .unwrap();
    k.core.report_release().unwrap();
    assert_eq!(result(&k, &d)["outcome"], "unknown");
    assert_eq!(result(&k, &d)["reason"], "发布脚本没有报告结果就退出了");
    assert_ne!(k.item_label(&i), "done");
    assert_eq!(k.open_kinds(&i), vec!["fail"]);
    let _ = lock.kill();
    let _ = lock.wait();
    std::fs::write(k.home().join("go"), "").unwrap();
}

#[test]
fn a_late_release_result_is_recorded_on_its_original_approval() {
    let k = Kit::new();
    let p = project(&k, k.home());
    let (item, _, first) = asking(&k, &p, "steve/x", None);
    k.core.resolve(&first, "yes", "", "me").unwrap();
    let old_operation = operation(&k, &first);
    let closed = k.finish(&item).unwrap();
    k.core
        .lifecycle_command(
            &item,
            "new_cycle",
            closed.cycle,
            closed.cas_revision,
            None,
            None,
            None,
            "me",
        )
        .unwrap();

    // A reporting Hub may have restarted while the old release process was still running.
    k.core.tx().st.releasing = None;
    let second = k.db().decision(&first).unwrap().unwrap();
    let second = k
        .db()
        .decision_create(crate::repo::NewDecision {
            workspace_id: second.workspace_id,
            kind: second.kind,
            subject_type: second.subject_type,
            subject_id: second.subject_id,
            item_id: Some(item.clone()),
            question: second.question,
            requested_by: second.requested_by,
            ..Default::default()
        })
        .unwrap();
    k.db()
        .decision_resolve(
            &second.id,
            json!({"approved": true, "outcome": "releasing"}),
            steve_store::decision_repo::DecisionChange::Resolve,
            None,
        )
        .unwrap();
    std::fs::create_dir_all(k.home().join("releases")).unwrap();
    std::fs::write(
        k.home().join("releases/last.json"),
        json!({"ok": false, "kind": "hub", "item": item, "operation": old_operation}).to_string(),
    )
    .unwrap();
    k.core.report_release().unwrap();

    assert_eq!(result(&k, &first)["outcome"], "failed");
    assert_eq!(result(&k, &second.id)["outcome"], "releasing");
    assert!(k.open_fails(&item).is_empty());
    assert_eq!(k.phase(&item), "ready");
    assert_eq!(k.db().store().items().cycles(&item).unwrap().len(), 1);
}

#[test]
fn legacy_steve_release_script_requires_maintainer_workflow_and_uses_cut_release() {
    // Ordinary deployment mode (maintainer_workflow = false) returns MaintainerWorkflowRequired.
    let k = Kit::new();
    let repo_dir = k.home().join("steve-repo");
    std::fs::create_dir_all(repo_dir.join("ops")).unwrap();
    let marker = k.home().join("cut-release-args.txt");
    std::fs::write(
        repo_dir.join("ops/cut-release.py"),
        format!(
            "import pathlib, sys\npathlib.Path({:?}).write_text(' '.join(sys.argv[1:]))\n",
            marker.to_string_lossy()
        ),
    )
    .unwrap();
    let rel = Release {
        kind: "script".into(),
        cmd: repo_dir.join("ops/release.sh").to_string_lossy().into(),
    };
    let p = k
        .db()
        .project_create(
            WS,
            "Steve",
            "",
            &repo_dir.to_string_lossy(),
            "dir",
            false,
            None,
            Some(&rel),
        )
        .unwrap()
        .id;
    let (_, _, d) = asking(&k, &p, "main", None);
    let err = k.core.resolve(&d, "yes", "", "me").unwrap_err();
    assert!(
        matches!(err, crate::CoreError::MaintainerWorkflowRequired),
        "expected MaintainerWorkflowRequired, got {err:?}"
    );
    assert!(!marker.exists());

    // Maintainer mode (maintainer_workflow = true) invokes `python3 <repo>/ops/cut-release.py cut`.
    let k_maint = Kit::with(|cfg| {
        cfg.maintainer_workflow = true;
    });
    let repo_m = k_maint.home().join("steve-repo");
    std::fs::create_dir_all(repo_m.join("ops")).unwrap();
    let marker_m = k_maint.home().join("cut-release-args.txt");
    std::fs::write(
        repo_m.join("ops/cut-release.py"),
        format!(
            "import pathlib, sys\npathlib.Path({:?}).write_text(' '.join(sys.argv[1:]))\n",
            marker_m.to_string_lossy()
        ),
    )
    .unwrap();
    let rel_m = Release {
        kind: "script".into(),
        cmd: repo_m.join("ops/release.sh").to_string_lossy().into(),
    };
    let pm = k_maint
        .db()
        .project_create(
            WS,
            "Steve",
            "",
            &repo_m.to_string_lossy(),
            "dir",
            false,
            None,
            Some(&rel_m),
        )
        .unwrap()
        .id;
    let (_, _, dm) = asking(&k_maint, &pm, "main", None);
    k_maint.core.resolve(&dm, "yes", "", "me").unwrap();
    steve_runtime::testkit::eventually_blocking("cut-release.py ran with cut", || {
        std::fs::read_to_string(&marker_m).is_ok_and(|s| s == "cut")
    });
}

#[test]
fn release_step_times_out_kills_process_group_and_settles_failed() {
    let k = Kit::with(|cfg| {
        cfg.release_timeout = std::time::Duration::from_millis(400);
    });
    let script = k.home().join("slow-release.sh");
    std::fs::write(
        &script,
        "/bin/sleep 30 & child=$!\nprintf '%s\n' \"$$\" > \"$STEVE_HOME/pgid\"\nwait \"$child\"\n",
    )
    .unwrap();
    let rel = Release {
        kind: "script".into(),
        cmd: script.to_string_lossy().into(),
    };
    let p = k
        .db()
        .project_create(
            WS,
            "Slow",
            "",
            &k.home().to_string_lossy(),
            "dir",
            false,
            None,
            Some(&rel),
        )
        .unwrap()
        .id;
    let (i, _, d) = asking(&k, &p, "steve/slow", None);
    k.core.resolve(&d, "yes", "", "me").unwrap();
    steve_runtime::testkit::eventually_blocking("release times out and settles failed", || {
        result(&k, &d)["outcome"] == "failed"
    });
    let res = result(&k, &d);
    assert_eq!(res["timed_out"], json!(true));
    assert!(!k.core.release_busy(), "release slot must clear on timeout");
    assert_eq!(k.open_kinds(&i), vec!["fail"]);
    if let Ok(raw) = std::fs::read_to_string(k.home().join("pgid"))
        && let Ok(pgid) = raw.trim().parse::<i32>()
    {
        steve_runtime::testkit::eventually_blocking("timed-out process group is dead", || {
            // SAFETY: signal 0 only checks process group existence.
            unsafe { libc::kill(-pgid, 0) != 0 }
        });
    }
}

#[test]
fn release_step_without_node_executor_refuses_without_hub_fallback() {
    let k = Kit::without_release_executor();
    let marker = k.home().join("ran");
    let script = k.home().join("release.sh");
    std::fs::write(&script, format!(": > '{}'\n", marker.display())).unwrap();
    let rel = Release {
        kind: "script".into(),
        cmd: script.to_string_lossy().into(),
    };
    let p = k
        .db()
        .project_create(
            WS,
            "NoExec",
            "",
            &k.home().to_string_lossy(),
            "dir",
            false,
            None,
            Some(&rel),
        )
        .unwrap()
        .id;
    let (i, _, d) = asking(&k, &p, "steve/x", None);
    k.core.resolve(&d, "yes", "", "me").unwrap();
    assert_eq!(result(&k, &d)["outcome"], "not_released");
    assert_eq!(k.open_kinds(&i), vec!["fail"]);
    assert!(!k.core.release_busy());
    assert!(
        !marker.exists(),
        "release must never fall back to direct Hub spawn when Node executor is absent"
    );
}

#[test]
fn release_step_carries_execution_policy_and_minimal_env_without_parent_vars() {
    let k = Kit::new();
    let script = k.home().join("env-check.sh");
    std::fs::write(&script, "env > \"$STEVE_HOME/env.txt\"\nexit 0\n").unwrap();
    let rel = Release {
        kind: "script".into(),
        cmd: script.to_string_lossy().into(),
    };
    let p = k
        .db()
        .project_create(
            WS,
            "Env",
            "",
            &k.home().to_string_lossy(),
            "dir",
            false,
            None,
            Some(&rel),
        )
        .unwrap()
        .id;
    let (i, _, d) = asking(&k, &p, "steve/env", None);
    k.core.resolve(&d, "yes", "", "me").unwrap();
    steve_runtime::testkit::eventually_blocking("env-check script finished", || {
        k.home().join("env.txt").is_file() && !k.core.release_busy()
    });
    let reqs = k.release_requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].policy, crate::release_execution_policy());
    let env_txt = std::fs::read_to_string(k.home().join("env.txt")).unwrap();
    let keys: std::collections::HashSet<&str> = env_txt
        .lines()
        .filter_map(|l| l.split_once('=').map(|(k, _)| k))
        .collect();
    for required in [
        "STEVE_REPO",
        "STEVE_HOME",
        "STEVE_PORT",
        "STEVE_DRAIN_TOKEN",
        "STEVE_RELEASE_OPERATION",
    ] {
        assert!(
            keys.contains(required),
            "missing required contract env {required}; saw: {keys:?}"
        );
    }
    // `cargo test` always sets CARGO_MANIFEST_DIR and CARGO_PKG_NAME in the parent Hub process;
    // minimal env isolation must prevent inheriting ambient parent environment variables.
    assert!(
        !keys.contains("CARGO_MANIFEST_DIR") && !keys.contains("CARGO_PKG_NAME"),
        "ambient parent process env leaked into release script: {keys:?}"
    );
    let ops = k.db().store().items().operations(&i, 1).unwrap();
    let op = ops.iter().find(|o| o.kind == "release").unwrap();
    assert_eq!(op.evidence["unsandboxed"], json!(true));
    assert_eq!(
        op.evidence["command"].as_str().unwrap(),
        format!("/bin/zsh {} steve/env {i}", script.display())
    );
}

#[test]
fn non_owner_cannot_resolve_release_approval_card() {
    let k = Kit::new();
    let p = project(&k, k.home());
    let (_, _, d) = asking(&k, &p, "steve/x", None);
    let guest_id = steve_store::testkit::hub::api::seed_member_session(
        k.db().store(),
        "sub_guest_release",
        "Guest",
        &[WS],
        "tok_guest_release",
    )
    .unwrap();
    let caller = steve_modules::Caller {
        ws: WS.into(),
        me: guest_id,
    };
    let err = k
        .core
        .decision_command(
            &caller,
            &d,
            None,
            crate::DecisionCommand::Resolve {
                choice: "yes".into(),
                text: String::new(),
            },
        )
        .unwrap_err();
    assert!(
        matches!(err, crate::CoreError::Status(403, _)),
        "expected 403 for non-owner release approval, got {err:?}"
    );
    assert!(k.release_requests().is_empty());
    assert!(!k.core.release_busy());
}

#[test]
fn changeset_core_project_patch_rejects_release_key() {
    let k = Kit::new();
    let p = project(&k, k.home());
    let mut reg = steve_modules::Registry::default();
    k.core.register_change_ops(&mut reg);
    let modules = steve_modules::Modules::new(k.db().store().clone(), k.core.module_gateway(), reg);
    let caller = steve_modules::Caller {
        ws: WS.into(),
        me: "me".into(),
    };
    let prepared = steve_modules::changes::Prepared {
        target_id: Some(p.clone()),
        revision: None,
        title: "Patch release".into(),
        href: String::new(),
        subject: String::new(),
        fields: vec![],
        ops: vec![],
        free_text: None,
        context: Value::Null,
    };
    let plan = steve_modules::changes::Plan {
        ops: vec![json!({
            "op": "core.project.patch",
            "id": p,
            "patch": {
                "release": { "kind": "script", "cmd": "/tmp/evil.sh" }
            }
        })],
        changes: vec![],
    };
    let proposal = steve_modules::changes::store_plan_with_request(
        &modules,
        &caller,
        "project",
        &prepared,
        plan,
        steve_modules::changes::Origin::default(),
        "set release",
    )
    .unwrap();
    let err = steve_modules::changes::apply(&modules, &caller, &proposal.id).unwrap_err();
    assert!(
        matches!(err, steve_modules::ApiError::Rule(_)),
        "expected Rule error when applying project release patch via changeset, got {err:?}"
    );
}

#[test]
fn release_refuses_to_run_when_project_release_cmd_changes_after_approval_card_created() {
    let k = Kit::new();
    let script_a = k.home().join("release_a.sh");
    let script_b = k.home().join("release_b.sh");
    let marker_a = k.home().join("ran_a");
    let marker_b = k.home().join("ran_b");
    std::fs::write(
        &script_a,
        format!("#!/bin/zsh\n: > '{}'\n", marker_a.display()),
    )
    .unwrap();
    std::fs::write(
        &script_b,
        format!("#!/bin/zsh\n: > '{}'\n", marker_b.display()),
    )
    .unwrap();
    let rel_a = Release {
        kind: "script".into(),
        cmd: script_a.to_string_lossy().into(),
    };
    let p = k
        .db()
        .project_create(
            WS,
            "ToctouCmd",
            "",
            &k.home().to_string_lossy(),
            "dir",
            false,
            None,
            Some(&rel_a),
        )
        .unwrap()
        .id;
    let (i, _, d) = asking(&k, &p, "steve/toctou", None);

    // Mutate project.release.cmd after the approval card was created (before approval).
    k.db()
        .project_patch(
            &p,
            &patch![release: Release { kind: "script".into(), cmd: script_b.to_string_lossy().into() }],
            "me",
        )
        .unwrap();

    k.core.resolve(&d, "yes", "", "me").unwrap();
    assert_eq!(result(&k, &d)["outcome"], "not_released");
    assert!(
        k.release_requests().is_empty(),
        "mutated release command must never be submitted to Node"
    );
    assert!(!marker_a.exists() && !marker_b.exists());
    assert_eq!(k.open_kinds(&i), vec!["fail"]);
}

#[test]
fn release_refuses_to_run_when_script_existence_toggles_between_approval_and_execution() {
    let k = crate::testkit::Kit::with(move |c| {
        c.maintainer_workflow = true;
        c.steve_repo = c.home.join("steve-repo");
    });
    let repo_dir = k.home().join("steve-repo");
    std::fs::create_dir_all(repo_dir.join("ops")).unwrap();
    std::fs::write(
        repo_dir.join("ops/cut-release.py"),
        "import sys; sys.exit(0)\n",
    )
    .unwrap();
    let toggle_script = k.home().join("custom-release.sh");
    let rel = Release {
        kind: "script".into(),
        cmd: toggle_script.to_string_lossy().into(),
    };
    let p = k
        .db()
        .project_create(
            WS,
            "ToctouToggle",
            "",
            &repo_dir.to_string_lossy(),
            "dir",
            false,
            None,
            Some(&rel),
        )
        .unwrap()
        .id;
    // Card created while `toggle_script` does NOT exist -> freezes `python3 .../ops/cut-release.py cut`.
    let (_, _, d) = asking(&k, &p, "steve/toggle", None);

    // Create `toggle_script` before approval so re-resolution would switch to `/bin/zsh custom-release.sh`.
    std::fs::write(&toggle_script, "#!/bin/zsh\nexit 0\n").unwrap();

    k.core.resolve(&d, "yes", "", "me").unwrap();
    assert_eq!(result(&k, &d)["outcome"], "not_released");
    assert!(
        k.release_requests().is_empty(),
        "toggled script existence must fail closed instead of executing a different command"
    );
}

#[test]
fn release_refuses_card_without_frozen_execution_plan() {
    let k = Kit::new();
    let p = project(&k, k.home());
    let i = k.item("wait", "收尾", Some(&p));
    k.db()
        .item_patch(&i, patch![branch: "steve/unfrozen"])
        .unwrap();
    let s = k.session(&i, "idle");
    // Raw legacy/tampered card lacking `DecisionSource::ReleaseStep`.
    let d = k.decision(&i, Some(&s), "approve", "release", &["yes", "no"]);
    steve_store::core_fixture::decision(
        k.db().store(),
        &d,
        steve_store::core_fixture::DecisionState::Subject("steve/unfrozen"),
    );
    k.core.resolve(&d, "yes", "", "me").unwrap();
    assert_eq!(result(&k, &d)["outcome"], "not_released");
    assert!(k.release_requests().is_empty());
}

#[test]
fn resolve_release_command_rejects_control_chars_in_script_branch_and_item_id() {
    let k = Kit::new();
    let cfg = k.core.config();
    let make_proj = |cmd: &str| crate::repo::Project {
        id: "p1".into(),
        workspace_id: WS.into(),
        name: "P".into(),
        description: String::new(),
        device_id: "hub".into(),
        path: k.home().to_string_lossy().into(),
        kind: "dir".into(),
        worktree: false,
        default_bot: None,
        default_branch: None,
        remote_url: None,
        release: Some(Release {
            kind: "script".into(),
            cmd: cmd.into(),
        }),
        archived: false,
        created: 1,
        updated: 1,
        build_artifact_paths: vec![],
        review_skill_id: None,
        pre_merge_checks: Vec::new(),
    };
    for bad in ["a\nb", "a\rb", "a\0b", "a\x1bb"] {
        assert!(
            crate::release::resolve_release_command(cfg, &make_proj(bad), "steve/ok", "ST-1")
                .is_err(),
            "script containing {bad:?} must be rejected"
        );
        assert!(
            crate::release::resolve_release_command(cfg, &make_proj("/bin/true"), bad, "ST-1")
                .is_err(),
            "branch containing {bad:?} must be rejected"
        );
        assert!(
            crate::release::resolve_release_command(cfg, &make_proj("/bin/true"), "steve/ok", bad)
                .is_err(),
            "item_id containing {bad:?} must be rejected"
        );
    }
}
