//! Contract tests for ItemView.analysis_report projection and WorkEvent::Item invalidation.
mod common;

use common::*;
use serde_json::json;
use steve_store::base::{
    ObjRef,
    links::{Links, NewLink},
};
use steve_store::testkit::{SqliteFixtures, sqlite_writer};
use steve_store::views::{Page, Views as _};
use steve_store::*;
use steve_types::{
    AnalysisPublishState, AnalysisReportKind, DomainEvent, ItemAnalysisReport, ItemPhase, WorkEvent,
};

const HEAD_1: &str = "1111111111111111111111111111111111111111";
const HEAD_2: &str = "2222222222222222222222222222222222222222";
const BASE_SHA: &str = "3333333333333333333333333333333333333333";

fn has_item_event(events: &[BusEvent], item_id: &str) -> bool {
    events.iter().any(|ev| {
        matches!(
            ev,
            BusEvent::Domain(DomainEvent::Work(WorkEvent::Item { ws, id }))
                if ws.as_str() == WS && id.as_str() == item_id
        )
    })
}

fn seed_steve_bot(store: &Store) {
    store
        .bots()
        .seed(
            "steve",
            true,
            &NewBot {
                name: "Steve".into(),
                harness: "claude".into(),
                ..Default::default()
            },
            WS,
        )
        .unwrap();
}

fn create_completed_item(store: &Store, title: &str, archived: bool) -> Item {
    let item = store
        .items()
        .create(
            WS,
            &NewItem {
                tags: task_tags(store, WS),
                title: title.into(),
                goal: format!("{title} goal"),
                bot_id: "steve".into(),
                project_id: None,
                kind: None,
                phase: None,
                source: None,
                parent: None,
                requested_by: Some("usr_dev".into()),
                title_fallback: false,
                origin: steve_types::ItemOrigin::Requested {
                    by: steve_types::RequestedBy::Member {
                        id: "usr_dev".into(),
                    },
                },
            },
        )
        .unwrap()
        .unwrap();
    if archived {
        store
            .items()
            .patch(
                &item.id,
                &ItemPatch {
                    archived: Some(true),
                    ..Default::default()
                },
            )
            .unwrap();
    }
    store
        .write(|tx| {
            lifecycle_write_in(
                tx,
                &item.id,
                &LifecycleWrite {
                    phase: ItemPhase::Closed,
                    cycle: item.cycle,
                    delivery_revision: item.delivery_revision,
                    outcome: Some("completed".into()),
                    closed_at: Some(1_000),
                    closed_reason: Some("done".into()),
                    ..Default::default()
                },
            )?;
            Ok::<_, StoreError>(())
        })
        .unwrap();
    item
}

fn seed_repo(store: &Store, repo_id: &str, enabled: bool) {
    store
        .write(|tx| {
            if Connections(tx).get("conn_gh")?.is_none() {
                let party =
                    Contacts::new(tx).insert(WS, &NewParty::new("contact", "Owner", "owner"))?;
                let acc = Accounts(tx).insert(
                    WS,
                    &account_rows::NewAccount {
                        system_id: "github".into(),
                        family: "code".into(),
                        party_id: party.id,
                        kind: "user".into(),
                        handle: "owner".into(),
                        handle_display: "owner".into(),
                        display_name: "Owner".into(),
                        verified: true,
                        confidence: 1.0,
                        source: "manual".into(),
                        source_label: "test".into(),
                    },
                )?;
                Connections(tx).insert(&ConnRow {
                    id: "conn_gh".into(),
                    workspace_id: WS.into(),
                    account_id: acc.id,
                    adapter: "github".into(),
                    auth: "oauth".into(),
                    granted_scopes: vec![],
                    caps: vec!["repo.read".into()],
                    disabled_caps: vec![],
                    credential_item: None,
                    status: "ok".into(),
                    health: HealthState::default(),
                    config: json!({}),
                    last_sync: None,
                    created_by: "owner".into(),
                    revision: 1,
                    created: 1,
                    updated: 1,
                })?;
            }
            github::insert_repo(
                tx,
                &github::RepoRow {
                    id: repo_id.into(),
                    workspace_id: WS.into(),
                    connection_id: "conn_gh".into(),
                    gh_id: 101,
                    owner: "acme".into(),
                    name: "demo".into(),
                    full_name: "acme/demo".into(),
                    default_branch: "main".into(),
                    private: false,
                    project_id: None,
                    ingest: "app".into(),
                    hook_id: None,
                    last_delivery: None,
                    poll_state: json!({}),
                    settings: json!({}),
                    enabled,
                    revision: 1,
                    created: 1_000,
                    updated: 1_000,
                },
            )
        })
        .unwrap();
}

fn upsert_pr_row(
    store: &Store,
    repo_id: &str,
    number: i64,
    state: &str,
    draft: bool,
    head_sha: &str,
) {
    store
        .write(|tx| {
            github::upsert_pr(
                tx,
                &github::PrRow {
                    id: format!("ghp_{number}"),
                    workspace_id: WS.into(),
                    repo_id: repo_id.into(),
                    number,
                    gh_id: 1000 + number,
                    title: format!("PR #{number}"),
                    url: format!("https://github.com/acme/demo/pull/{number}"),
                    state: state.into(),
                    draft,
                    head_ref: "topic".into(),
                    head_sha: head_sha.into(),
                    base_ref: "main".into(),
                    author_login: "dev".into(),
                    author_account_id: None,
                    opened_by: "other".into(),
                    body_excerpt: String::new(),
                    checks_state: "none".into(),
                    review_state: "none".into(),
                    mergeable: None,
                    item_id: None,
                    link_source: None,
                    created: 1_000,
                    updated: 2_000,
                    merged_at: None,
                    closed_at: None,
                },
            )
        })
        .unwrap();
}

fn upsert_issue_row(store: &Store, repo_id: &str, number: i64, state: &str) {
    store
        .write(|tx| {
            github::upsert_issue(
                tx,
                &github::IssueRow {
                    id: format!("ghi_{number}"),
                    workspace_id: WS.into(),
                    repo_id: repo_id.into(),
                    number,
                    title: format!("Issue #{number}"),
                    url: format!("https://github.com/acme/demo/issues/{number}"),
                    state: state.into(),
                    labels: vec![],
                    author_login: "dev".into(),
                    author_account_id: None,
                    item_id: None,
                    created: 1_000,
                    updated: 2_000,
                },
            )
        })
        .unwrap();
}

fn link_analysis(store: &Store, item_id: &str, subject: &github::AnalysisSubject, event_id: &str) {
    store
        .write(|tx| {
            github::add_analysis_link(tx, WS, item_id, event_id, subject, "Findings attached.")?;
            Ok::<_, StoreError>(())
        })
        .unwrap();
}

#[test]
fn ordinary_items_and_report_states_project_truthfully_across_views() {
    let t = fresh();
    t.store
        .bots()
        .seed(
            "steve",
            true,
            &NewBot {
                name: "Steve".into(),
                harness: "claude".into(),
                ..Default::default()
            },
            WS,
        )
        .unwrap();

    // Even a title saying "PR 评审" must NOT be classified as a report without github_analysis link.
    let ordinary = create_completed_item(&t.store, "PR 评审会议纪要 #999", false);
    let report = create_completed_item(&t.store, "PR 评审 #42 acme/demo", false);
    let archived_report = create_completed_item(&t.store, "Issue 初筛 #7 acme/demo", true);

    seed_repo(&t.store, "ghr_1", true);
    upsert_pr_row(&t.store, "ghr_1", 42, "open", false, HEAD_1);
    t.store
        .write(|tx| {
            github::upsert_issue(
                tx,
                &github::IssueRow {
                    id: "ghi_7".into(),
                    workspace_id: WS.into(),
                    repo_id: "ghr_1".into(),
                    number: 7,
                    title: "Bug #7".into(),
                    url: "https://github.com/acme/demo/issues/7".into(),
                    state: "open".into(),
                    labels: vec![],
                    author_login: "dev".into(),
                    author_account_id: None,
                    item_id: None,
                    created: 1_000,
                    updated: 1_000,
                },
            )
        })
        .unwrap();

    t.events.take();
    let pr_subject = github::AnalysisSubject {
        kind: AnalysisReportKind::PrReview,
        repo_id: "ghr_1".into(),
        number: 42,
        head: Some(HEAD_1.into()),
        base: Some(BASE_SHA.into()),
    };
    link_analysis(&t.store, &report.id, &pr_subject, "ev_pr_1");
    assert!(
        has_item_event(&t.events.take(), &report.id),
        "linking github_analysis must emit WorkEvent::Item"
    );

    let issue_subject = github::AnalysisSubject {
        kind: AnalysisReportKind::IssueTriage,
        repo_id: "ghr_1".into(),
        number: 7,
        head: None,
        base: None,
    };
    link_analysis(&t.store, &archived_report.id, &issue_subject, "ev_issue_1");
    t.events.take();

    // Check hot_isolated(), of(), archived()
    let hot_batch = t.store.read(|c| c.item_views().hot_isolated()).unwrap();
    assert!(
        hot_batch.skipped.is_empty(),
        "skipped: {:?}",
        hot_batch.skipped
    );
    let hot = hot_batch.views;
    let ord_view = hot.iter().find(|v| v.id.as_str() == ordinary.id).unwrap();
    assert!(!ord_view.is_analysis_report);
    assert_eq!(ord_view.analysis_report, None);
    let rep_view = hot.iter().find(|v| v.id.as_str() == report.id).unwrap();
    assert!(rep_view.is_analysis_report);
    assert_eq!(
        rep_view.analysis_report,
        Some(ItemAnalysisReport {
            kind: AnalysisReportKind::PrReview,
            state: AnalysisPublishState::Available,
            error: None,
            url: None,
        })
    );

    let by_id = t
        .store
        .read(|c| {
            c.item_views()
                .of(WS, &[ordinary.id.clone(), report.id.clone()])
        })
        .unwrap();
    let by_id_rep = by_id.iter().find(|v| v.id.as_str() == report.id).unwrap();
    assert!(by_id_rep.is_analysis_report);
    assert_eq!(by_id_rep.analysis_report, rep_view.analysis_report);
    let by_id_ord = by_id.iter().find(|v| v.id.as_str() == ordinary.id).unwrap();
    assert!(!by_id_ord.is_analysis_report);
    assert_eq!(by_id_ord.analysis_report, None);

    let (arch, _) = t
        .store
        .read(|c| {
            c.item_views().archived(
                WS,
                &Page {
                    before: None,
                    limit: 50,
                },
            )
        })
        .unwrap();
    let arch_rep = arch
        .iter()
        .find(|v| v.id.as_str() == archived_report.id)
        .unwrap();
    assert!(arch_rep.is_analysis_report);
    assert_eq!(
        arch_rep.analysis_report,
        Some(ItemAnalysisReport {
            kind: AnalysisReportKind::IssueTriage,
            state: AnalysisPublishState::Available,
            error: None,
            url: None,
        })
    );

    // 1. Open comment decision -> Approval + WorkEvent::Item
    let rev = format!(
        "{}digest1",
        github::analysis_decision_subject_prefix(&report.id, &pr_subject)
    );
    let dec = t
        .store
        .write(|tx| {
            DecisionRows(tx).open(&NewDecision {
                workspace_id: WS.into(),
                kind: "approve".into(),
                subject_type: github::COMMENT_SUBJECT_TYPE.into(),
                subject_id: "ghp_42".into(),
                item_id: Some(report.id.clone()),
                session_id: None,
                question: "Allow posting draft?".into(),
                question_template: None,
                draft: Some("draft".into()),
                options: Some(vec!["yes".into(), "no".into()]),
                requested_by: github::ANALYSIS_APPROVAL_ACTOR.into(),
                source: Some(DecisionSource::Revision {
                    revision: rev.clone(),
                }),
                wait: None,
            })
        })
        .unwrap();
    assert!(has_item_event(&t.events.take(), &report.id));
    let view = t
        .store
        .read(|c| c.item_views().of(WS, std::slice::from_ref(&report.id)))
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(
        view.analysis_report.as_ref().map(|r| r.state),
        Some(AnalysisPublishState::Approval)
    );

    // 2. Decline ("no") -> Declined + WorkEvent::Item
    t.store
        .write(|tx| {
            DecisionRows(tx).apply(
                &dec,
                decision_repo::DecisionChange::Resolve,
                &json!({"choice": "no"}),
                None,
            )
        })
        .unwrap();
    assert!(has_item_event(&t.events.take(), &report.id));
    let view = t
        .store
        .read(|c| c.item_views().of(WS, std::slice::from_ref(&report.id)))
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(
        view.analysis_report.as_ref().map(|r| r.state),
        Some(AnalysisPublishState::Declined)
    );

    // 3. Separate report item exercises Pending -> Running -> Unknown -> Failed -> Done
    let effect_report = create_completed_item(&t.store, "PR 评审 #44 acme/demo", false);
    upsert_pr_row(&t.store, "ghr_1", 44, "open", false, HEAD_1);
    let subj_44 = github::AnalysisSubject {
        kind: AnalysisReportKind::PrReview,
        repo_id: "ghr_1".into(),
        number: 44,
        head: Some(HEAD_1.into()),
        base: Some(BASE_SHA.into()),
    };
    link_analysis(&t.store, &effect_report.id, &subj_44, "ev_pr_44");
    t.events.take();
    let rev2 = format!(
        "{}digest2",
        github::analysis_decision_subject_prefix(&effect_report.id, &subj_44)
    );
    let dec2 = t
        .store
        .write(|tx| {
            let d = DecisionRows(tx).open(&NewDecision {
                workspace_id: WS.into(),
                kind: "approve".into(),
                subject_type: github::COMMENT_SUBJECT_TYPE.into(),
                subject_id: "ghp_44".into(),
                item_id: Some(effect_report.id.clone()),
                session_id: None,
                question: "Allow posting draft 2?".into(),
                question_template: None,
                draft: Some("draft 2".into()),
                options: Some(vec!["yes".into(), "no".into()]),
                requested_by: github::ANALYSIS_APPROVAL_ACTOR.into(),
                source: Some(DecisionSource::Revision { revision: rev2 }),
                wait: None,
            })?;
            DecisionRows(tx).apply(
                &d,
                decision_repo::DecisionChange::Resolve,
                &json!({"choice": "yes"}),
                None,
            )?;
            github::insert_effect(tx, WS, &d.id, "comment", 1_000)?;
            Ok::<_, StoreError>(d)
        })
        .unwrap();
    assert!(has_item_event(&t.events.take(), &effect_report.id));
    let effect = t
        .store
        .read(|c| github::effect_of(c, &dec2.id))
        .unwrap()
        .unwrap();
    assert_eq!(
        t.store
            .read(|c| c
                .item_views()
                .of(WS, std::slice::from_ref(&effect_report.id)))
            .unwrap()[0]
            .analysis_report
            .as_ref()
            .map(|r| r.state),
        Some(AnalysisPublishState::Pending)
    );

    t.store
        .write(|tx| github::claim_effect(tx, &effect.id, 0, 2_000))
        .unwrap();
    assert!(has_item_event(&t.events.take(), &effect_report.id));
    assert_eq!(
        t.store
            .read(|c| c
                .item_views()
                .of(WS, std::slice::from_ref(&effect_report.id)))
            .unwrap()[0]
            .analysis_report
            .as_ref()
            .map(|r| r.state),
        Some(AnalysisPublishState::Running)
    );

    t.store
        .write(|tx| github::interrupted_effects(tx, 3_000, 4_000))
        .unwrap();
    assert!(has_item_event(&t.events.take(), &effect_report.id));
    assert_eq!(
        t.store
            .read(|c| c
                .item_views()
                .of(WS, std::slice::from_ref(&effect_report.id)))
            .unwrap()[0]
            .analysis_report
            .as_ref()
            .map(|r| r.state),
        Some(AnalysisPublishState::Unknown)
    );

    t.store
        .write(|tx| {
            github::settle_effect(
                tx,
                &effect.id,
                "failed",
                None,
                Some("GitHub refused comment"),
                &json!({}),
                5_000,
            )
        })
        .unwrap();
    assert!(has_item_event(&t.events.take(), &effect_report.id));
    let failed_view = t
        .store
        .read(|c| {
            c.item_views()
                .of(WS, std::slice::from_ref(&effect_report.id))
        })
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(
        failed_view.analysis_report,
        Some(ItemAnalysisReport {
            kind: AnalysisReportKind::PrReview,
            state: AnalysisPublishState::Failed,
            error: Some("GitHub refused comment".into()),
            url: None,
        })
    );

    let comment_url = "https://github.com/acme/demo/pull/44#issuecomment-1";
    t.store
        .write(|tx| {
            github::settle_effect(
                tx,
                &effect.id,
                "done",
                None,
                None,
                &json!({"comment": 1, "url": comment_url}),
                6_000,
            )
        })
        .unwrap();
    assert!(has_item_event(&t.events.take(), &effect_report.id));
    let done_view = t
        .store
        .read(|c| {
            c.item_views()
                .of(WS, std::slice::from_ref(&effect_report.id))
        })
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(
        done_view.analysis_report,
        Some(ItemAnalysisReport {
            kind: AnalysisReportKind::PrReview,
            state: AnalysisPublishState::Done,
            error: None,
            url: Some(comment_url.into()),
        })
    );

    // 4. Fresh report item becomes Stale + emits WorkEvent::Item when PR head_sha changes, draft turns true, closed, or repo disabled.
    let stale_item = create_completed_item(&t.store, "PR 评审 #43 acme/demo", false);
    upsert_pr_row(&t.store, "ghr_1", 43, "open", false, HEAD_1);
    let subj_43 = github::AnalysisSubject {
        kind: AnalysisReportKind::PrReview,
        repo_id: "ghr_1".into(),
        number: 43,
        head: Some(HEAD_1.into()),
        base: Some(BASE_SHA.into()),
    };
    link_analysis(&t.store, &stale_item.id, &subj_43, "ev_pr_43");
    t.events.take();

    upsert_pr_row(&t.store, "ghr_1", 43, "open", false, HEAD_2);
    assert!(
        has_item_event(&t.events.take(), &stale_item.id),
        "PR head change must emit WorkEvent::Item"
    );
    assert_eq!(
        t.store
            .read(|c| c.item_views().of(WS, std::slice::from_ref(&stale_item.id)))
            .unwrap()[0]
            .analysis_report
            .as_ref()
            .map(|r| r.state),
        Some(AnalysisPublishState::Stale)
    );

    // Restoring head works back to Available; closing issue makes archived_report Stale + emits WorkEvent::Item.
    t.events.take();
    t.store
        .write(|tx| {
            github::upsert_issue(
                tx,
                &github::IssueRow {
                    id: "ghi_7".into(),
                    workspace_id: WS.into(),
                    repo_id: "ghr_1".into(),
                    number: 7,
                    title: "Bug #7".into(),
                    url: "https://github.com/acme/demo/issues/7".into(),
                    state: "closed".into(),
                    labels: vec![],
                    author_login: "dev".into(),
                    author_account_id: None,
                    item_id: None,
                    created: 1_000,
                    updated: 2_000,
                },
            )
        })
        .unwrap();
    assert!(has_item_event(&t.events.take(), &archived_report.id));
    let (arch2, _) = t
        .store
        .read(|c| {
            c.item_views().archived(
                WS,
                &Page {
                    before: None,
                    limit: 50,
                },
            )
        })
        .unwrap();
    assert_eq!(
        arch2
            .iter()
            .find(|v| v.id.as_str() == archived_report.id)
            .unwrap()
            .analysis_report
            .as_ref()
            .map(|r| r.state),
        Some(AnalysisPublishState::Stale)
    );
}

#[test]
fn expire_gh_effects_delete_repo_and_late_target_upsert_emit_item_events() {
    let t = fresh();
    t.store
        .bots()
        .seed(
            "steve",
            true,
            &NewBot {
                name: "Steve".into(),
                harness: "claude".into(),
                ..Default::default()
            },
            WS,
        )
        .unwrap();

    let pending_item = create_completed_item(&t.store, "PR 评审 #50 acme/demo", false);
    let running_item = create_completed_item(&t.store, "PR 评审 #51 acme/demo", false);
    seed_repo(&t.store, "ghr_exp", true);
    upsert_pr_row(&t.store, "ghr_exp", 50, "open", false, HEAD_1);
    upsert_pr_row(&t.store, "ghr_exp", 51, "open", false, HEAD_1);

    let seed_effect = |item_id: &str, number: i64, ev: &str, mark_running: bool| {
        let subj = github::AnalysisSubject {
            kind: AnalysisReportKind::PrReview,
            repo_id: "ghr_exp".into(),
            number,
            head: Some(HEAD_1.into()),
            base: Some(BASE_SHA.into()),
        };
        link_analysis(&t.store, item_id, &subj, ev);
        let rev = format!(
            "{}digest",
            github::analysis_decision_subject_prefix(item_id, &subj)
        );
        let dec = t
            .store
            .write(|tx| {
                let d = DecisionRows(tx).open(&NewDecision {
                    workspace_id: WS.into(),
                    kind: "approve".into(),
                    subject_type: github::COMMENT_SUBJECT_TYPE.into(),
                    subject_id: format!("ghp_{number}"),
                    item_id: Some(item_id.to_owned()),
                    session_id: None,
                    question: "Allow?".into(),
                    question_template: None,
                    draft: Some("draft".into()),
                    options: Some(vec!["yes".into(), "no".into()]),
                    requested_by: github::ANALYSIS_APPROVAL_ACTOR.into(),
                    source: Some(DecisionSource::Revision { revision: rev }),
                    wait: None,
                })?;
                DecisionRows(tx).apply(
                    &d,
                    decision_repo::DecisionChange::Resolve,
                    &json!({"choice": "yes"}),
                    None,
                )?;
                github::insert_effect(tx, WS, &d.id, "comment", 1_000)?;
                Ok::<_, StoreError>(d)
            })
            .unwrap();
        if mark_running {
            let eff = t
                .store
                .read(|c| github::effect_of(c, &dec.id))
                .unwrap()
                .unwrap();
            t.store
                .write(|tx| github::claim_effect(tx, &eff.id, 0, 2_000))
                .unwrap();
        }
    };

    seed_effect(&pending_item.id, 50, "ev_exp_50", false);
    seed_effect(&running_item.id, 51, "ev_exp_51", true);
    t.events.take();

    // 1. Timeout expiry (`pending -> failed` and `running -> unknown`) must emit WorkEvent::Item.
    let expired = t
        .store
        .write(|tx| wait_repo::expire_gh_effects(tx, i64::MAX / 2, 10))
        .unwrap();
    assert_eq!(expired, 2);
    let events = t.events.take();
    assert!(
        has_item_event(&events, &pending_item.id),
        "expire_gh_effects pending->failed must emit WorkEvent::Item"
    );
    assert!(
        has_item_event(&events, &running_item.id),
        "expire_gh_effects running->unknown must emit WorkEvent::Item"
    );
    assert_eq!(
        t.store
            .read(|c| c
                .item_views()
                .of(WS, std::slice::from_ref(&pending_item.id)))
            .unwrap()[0]
            .analysis_report
            .as_ref()
            .map(|r| r.state),
        Some(AnalysisPublishState::Failed)
    );
    assert_eq!(
        t.store
            .read(|c| c
                .item_views()
                .of(WS, std::slice::from_ref(&running_item.id)))
            .unwrap()[0]
            .analysis_report
            .as_ref()
            .map(|r| r.state),
        Some(AnalysisPublishState::Unknown)
    );

    // 2. delete_repo and late-arriving local PR / Issue sync (prev.is_none()) must emit WorkEvent::Item.
    let fresh_report = create_completed_item(&t.store, "PR 评审 #52 acme/demo", false);
    upsert_pr_row(&t.store, "ghr_exp", 52, "open", false, HEAD_1);
    let subj_52 = github::AnalysisSubject {
        kind: AnalysisReportKind::PrReview,
        repo_id: "ghr_exp".into(),
        number: 52,
        head: Some(HEAD_1.into()),
        base: Some(BASE_SHA.into()),
    };
    link_analysis(&t.store, &fresh_report.id, &subj_52, "ev_exp_52");
    t.events.take();

    t.store
        .write(|tx| github::delete_repo(tx, "ghr_exp"))
        .unwrap();
    assert!(
        has_item_event(&t.events.take(), &fresh_report.id),
        "delete_repo must emit WorkEvent::Item"
    );
    assert_eq!(
        t.store
            .read(|c| c
                .item_views()
                .of(WS, std::slice::from_ref(&fresh_report.id)))
            .unwrap()[0]
            .analysis_report
            .as_ref()
            .map(|r| r.state),
        Some(AnalysisPublishState::Stale)
    );

    // Report saved BEFORE local PR and Issue rows are synced into gh_prs / gh_issues.
    seed_repo(&t.store, "ghr_late_sync", true);
    let late_pr_report = create_completed_item(&t.store, "PR 评审 #53 acme/demo", false);
    let subj_53 = github::AnalysisSubject {
        kind: AnalysisReportKind::PrReview,
        repo_id: "ghr_late_sync".into(),
        number: 53,
        head: Some(HEAD_1.into()),
        base: Some(BASE_SHA.into()),
    };
    link_analysis(&t.store, &late_pr_report.id, &subj_53, "ev_exp_53");

    let late_issue_report = create_completed_item(&t.store, "Issue 初筛 #54 acme/demo", false);
    let subj_54 = github::AnalysisSubject {
        kind: AnalysisReportKind::IssueTriage,
        repo_id: "ghr_late_sync".into(),
        number: 54,
        head: None,
        base: None,
    };
    link_analysis(&t.store, &late_issue_report.id, &subj_54, "ev_exp_54");
    assert_eq!(
        t.store
            .read(|c| c.item_views().of(
                WS,
                &[late_pr_report.id.clone(), late_issue_report.id.clone()],
            ))
            .unwrap()
            .into_iter()
            .map(|v| (v.id.to_string(), v.analysis_report.map(|r| r.state)))
            .collect::<std::collections::HashMap<_, _>>(),
        std::collections::HashMap::from([
            (late_pr_report.id.clone(), Some(AnalysisPublishState::Stale)),
            (
                late_issue_report.id.clone(),
                Some(AnalysisPublishState::Stale)
            ),
        ])
    );

    t.events.take();
    upsert_pr_row(&t.store, "ghr_late_sync", 53, "open", false, HEAD_1);
    assert!(
        has_item_event(&t.events.take(), &late_pr_report.id),
        "late upsert_pr inserting local PR row after report save must emit WorkEvent::Item"
    );
    upsert_issue_row(&t.store, "ghr_late_sync", 54, "open");
    assert!(
        has_item_event(&t.events.take(), &late_issue_report.id),
        "late upsert_issue inserting local Issue row after report save must emit WorkEvent::Item"
    );
    let late_views: std::collections::HashMap<String, _> = t
        .store
        .read(|c| {
            c.item_views().of(
                WS,
                &[late_pr_report.id.clone(), late_issue_report.id.clone()],
            )
        })
        .unwrap()
        .into_iter()
        .map(|v| (v.id.to_string(), v.analysis_report.map(|r| r.state)))
        .collect();
    assert_eq!(
        late_views[&late_pr_report.id],
        Some(AnalysisPublishState::Available)
    );
    assert_eq!(
        late_views[&late_issue_report.id],
        Some(AnalysisPublishState::Available)
    );
}

#[test]
fn carrier_link_without_index_links_does_not_emit_after_cutover() {
    let t = fresh();
    seed_steve_bot(&t.store);
    seed_repo(&t.store, "ghr_leg", true);
    upsert_pr_row(&t.store, "ghr_leg", 77, "open", false, HEAD_1);
    let legacy_item = create_completed_item(&t.store, "Legacy PR 评审 #77 acme/demo", false);
    let subj = github::AnalysisSubject {
        kind: AnalysisReportKind::PrReview,
        repo_id: "ghr_leg".into(),
        number: 77,
        head: Some(HEAD_1.into()),
        base: Some(BASE_SHA.into()),
    };
    // Insert only the main `github_analysis` link + `github_pr_review_carrier`, omitting
    // `github_analysis_target` and `github_analysis_repo` (legacy rows are backfilled by migration 174).
    t.store
        .write(|tx| {
            let mut main = NewLink::new(
                ObjRef::new("item", &legacy_item.id),
                github::ANALYSIS_RESULT_PREDICATE,
                ObjRef::new("event", "ev_leg_77"),
                "github",
            );
            main.props = json!({ "subject": subj, "report": "Legacy report." });
            Links(tx).add(WS, &main)?;
            Links(tx).add(
                WS,
                &NewLink::new(
                    ObjRef::new("item", &legacy_item.id),
                    github::PR_CARRIER_PREDICATE,
                    ObjRef::new(
                        github::PR_TARGET_OBJECT_KIND,
                        &github::target_object_id("ghr_leg", 77),
                    ),
                    "github",
                ),
            )?;
            Ok::<_, StoreError>(())
        })
        .unwrap();
    t.events.take();

    upsert_pr_row(&t.store, "ghr_leg", 77, "open", false, HEAD_2);
    assert!(
        !has_item_event(&t.events.take(), &legacy_item.id),
        "single-path invalidation must not query carrier links after migration 174 cutover"
    );

    t.store
        .write(|tx| github::delete_repo(tx, "ghr_leg"))
        .unwrap();
    assert!(
        !has_item_event(&t.events.take(), &legacy_item.id),
        "single-path invalidation must not range-scan carrier links on delete_repo"
    );

    let carrier_only = create_completed_item(&t.store, "PR #78 carrier only", false);
    t.store
        .write(|tx| {
            Links(tx).add(
                WS,
                &NewLink::new(
                    ObjRef::new("item", &carrier_only.id),
                    github::PR_CARRIER_PREDICATE,
                    ObjRef::new(
                        github::PR_TARGET_OBJECT_KIND,
                        &github::target_object_id("ghr_leg", 78),
                    ),
                    "github",
                ),
            )?;
            Ok::<_, StoreError>(())
        })
        .unwrap();
    let carrier_views = t
        .store
        .read(|c| {
            c.item_views()
                .of(WS, &[legacy_item.id.clone(), carrier_only.id.clone()])
        })
        .unwrap();
    assert!(
        carrier_views
            .iter()
            .find(|v| v.id.as_str() == legacy_item.id)
            .unwrap()
            .is_analysis_report,
        "item with github_analysis link must report is_analysis_report=true even without index links"
    );
    assert!(
        !carrier_views
            .iter()
            .find(|v| v.id.as_str() == carrier_only.id)
            .unwrap()
            .is_analysis_report,
        "carrier link alone without github_analysis must keep is_analysis_report=false"
    );
}

#[test]
fn batch_hydration_tolerates_corrupt_and_scalar_subject_props() {
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct WarnLog(Arc<Mutex<Vec<String>>>);

    struct FieldFmt<'a>(&'a mut String);
    impl tracing::field::Visit for FieldFmt<'_> {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            if !self.0.is_empty() {
                self.0.push(' ');
            }
            self.0.push_str(&format!("{}={value:?}", field.name()));
        }
    }

    impl tracing::Subscriber for WarnLog {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, e: &tracing::Event<'_>) {
            if *e.metadata().level() == tracing::Level::WARN
                && e.metadata().target().contains("github::analysis")
            {
                let mut line = String::new();
                e.record(&mut FieldFmt(&mut line));
                self.0.lock().unwrap().push(line);
            }
        }
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    let t = fresh();
    seed_steve_bot(&t.store);
    seed_repo(&t.store, "ghr_bad", true);
    upsert_pr_row(&t.store, "ghr_bad", 1, "open", false, HEAD_1);
    upsert_pr_row(&t.store, "ghr_bad", 2, "open", false, HEAD_1);
    upsert_pr_row(&t.store, "ghr_bad", 3, "open", false, HEAD_1);
    upsert_pr_row(&t.store, "ghr_bad", 4, "open", false, HEAD_1);

    let ok1 = create_completed_item(&t.store, "Valid 1", false);
    let corrupt = create_completed_item(&t.store, "Corrupt object subject", false);
    let scalar = create_completed_item(&t.store, "Scalar subject", false);
    let malformed = create_completed_item(&t.store, "Malformed non-JSON props", false);
    let old_bad_new_good = create_completed_item(&t.store, "Old malformed then new valid", false);
    let old_good_new_bad = create_completed_item(&t.store, "Old valid then new malformed", false);
    let ok2 = create_completed_item(&t.store, "Valid 2", false);

    let subj1 = github::AnalysisSubject {
        kind: AnalysisReportKind::PrReview,
        repo_id: "ghr_bad".into(),
        number: 1,
        head: Some(HEAD_1.into()),
        base: Some(BASE_SHA.into()),
    };
    let subj2 = github::AnalysisSubject {
        kind: AnalysisReportKind::PrReview,
        repo_id: "ghr_bad".into(),
        number: 2,
        head: Some(HEAD_1.into()),
        base: Some(BASE_SHA.into()),
    };
    let subj3 = github::AnalysisSubject {
        kind: AnalysisReportKind::PrReview,
        repo_id: "ghr_bad".into(),
        number: 3,
        head: Some(HEAD_1.into()),
        base: Some(BASE_SHA.into()),
    };
    let subj4 = github::AnalysisSubject {
        kind: AnalysisReportKind::PrReview,
        repo_id: "ghr_bad".into(),
        number: 4,
        head: Some(HEAD_1.into()),
        base: Some(BASE_SHA.into()),
    };
    link_analysis(&t.store, &ok1.id, &subj1, "ev_ok1");
    link_analysis(&t.store, &ok2.id, &subj2, "ev_ok2");
    link_analysis(&t.store, &old_bad_new_good.id, &subj3, "ev_obng_good");
    link_analysis(&t.store, &old_good_new_bad.id, &subj4, "ev_ognb_good");

    t.store
        .write(|tx| {
            let mut c_link = NewLink::new(
                ObjRef::new("item", &corrupt.id),
                github::ANALYSIS_RESULT_PREDICATE,
                ObjRef::new("event", "ev_corrupt"),
                "github",
            );
            c_link.props = json!({ "subject": { "kind": "bogus" }, "report": "bad" });
            Links(tx).add(WS, &c_link)?;

            let mut s_link = NewLink::new(
                ObjRef::new("item", &scalar.id),
                github::ANALYSIS_RESULT_PREDICATE,
                ObjRef::new("event", "ev_scalar"),
                "github",
            );
            s_link.props = json!({ "subject": 123, "report": "scalar" });
            Links(tx).add(WS, &s_link)?;

            let m_link = NewLink::new(
                ObjRef::new("item", &malformed.id),
                github::ANALYSIS_RESULT_PREDICATE,
                ObjRef::new("event", "ev_malformed"),
                "github",
            );
            Links(tx).add(WS, &m_link)?;
            let obng_bad = NewLink::new(
                ObjRef::new("item", &old_bad_new_good.id),
                github::ANALYSIS_RESULT_PREDICATE,
                ObjRef::new("event", "ev_obng_bad"),
                "github",
            );
            Links(tx).add(WS, &obng_bad)?;
            let ognb_bad = NewLink::new(
                ObjRef::new("item", &old_good_new_bad.id),
                github::ANALYSIS_RESULT_PREDICATE,
                ObjRef::new("event", "ev_ognb_bad"),
                "github",
            );
            Links(tx).add(WS, &ognb_bad)?;

            let conn = sqlite_writer(tx);
            conn.execute(
                "UPDATE links SET props = '{not valid json SECRET_MARKER' WHERE workspace_id = ?1 AND subject_id = ?2 AND object_id = 'ev_malformed'",
                [WS, malformed.id.as_str()],
            )?;
            // Make ev_obng_bad OLDER (created = 1) than ev_obng_good (created = 200): S1 skips older row cleanly.
            conn.execute(
                "UPDATE links SET props = '{old malformed SECRET_OLD', created = 1 WHERE workspace_id = ?1 AND subject_id = ?2 AND object_id = 'ev_obng_bad'",
                [WS, old_bad_new_good.id.as_str()],
            )?;
            conn.execute(
                "UPDATE links SET created = 200 WHERE workspace_id = ?1 AND subject_id = ?2 AND object_id = 'ev_obng_good'",
                [WS, old_bad_new_good.id.as_str()],
            )?;
            // Make ev_ognb_bad NEWER (created = 200) than ev_ognb_good (created = 1): latest row wins -> None.
            conn.execute(
                "UPDATE links SET created = 1 WHERE workspace_id = ?1 AND subject_id = ?2 AND object_id = 'ev_ognb_good'",
                [WS, old_good_new_bad.id.as_str()],
            )?;
            conn.execute(
                "UPDATE links SET props = '{new malformed SECRET_NEW', created = 200 WHERE workspace_id = ?1 AND subject_id = ?2 AND object_id = 'ev_ognb_bad'",
                [WS, old_good_new_bad.id.as_str()],
            )?;
            Ok::<_, StoreError>(())
        })
        .unwrap();

    let ids: Vec<String> = vec![
        ok1.id.clone(),
        corrupt.id.clone(),
        scalar.id.clone(),
        malformed.id.clone(),
        old_bad_new_good.id.clone(),
        old_good_new_bad.id.clone(),
        ok2.id.clone(),
    ];
    let warns = WarnLog::default();
    let views = tracing::subscriber::with_default(warns.clone(), || {
        t.store.read(|c| c.item_views().of(WS, &ids)).unwrap()
    });
    let by_id: std::collections::HashMap<String, _> =
        views.into_iter().map(|v| (v.id.to_string(), v)).collect();

    for expected in [
        &ok1.id,
        &corrupt.id,
        &scalar.id,
        &malformed.id,
        &old_bad_new_good.id,
        &old_good_new_bad.id,
        &ok2.id,
    ] {
        assert!(
            by_id[expected].is_analysis_report,
            "github_analysis link owner {expected} must keep is_analysis_report=true even when analysis_report is None"
        );
    }
    assert_eq!(
        by_id[&ok1.id].analysis_report.as_ref().map(|r| r.state),
        Some(AnalysisPublishState::Available)
    );
    assert_eq!(by_id[&corrupt.id].analysis_report, None);
    assert_eq!(by_id[&scalar.id].analysis_report, None);
    assert_eq!(by_id[&malformed.id].analysis_report, None);
    assert_eq!(
        by_id[&old_bad_new_good.id]
            .analysis_report
            .as_ref()
            .map(|r| r.state),
        Some(AnalysisPublishState::Available)
    );
    assert_eq!(by_id[&old_good_new_bad.id].analysis_report, None);
    assert_eq!(
        by_id[&ok2.id].analysis_report.as_ref().map(|r| r.state),
        Some(AnalysisPublishState::Available)
    );

    // hot_isolated() must also succeed despite malformed JSON props in active items.
    let hot_batch = t.store.read(|c| c.item_views().hot_isolated()).unwrap();
    assert!(
        hot_batch.skipped.is_empty(),
        "skipped: {:?}",
        hot_batch.skipped
    );
    let hot = hot_batch.views;
    assert!(hot.iter().any(|v| v.id.as_str() == ok1.id));
    for expected in [&corrupt.id, &scalar.id, &malformed.id, &old_good_new_bad.id] {
        let view = hot.iter().find(|v| v.id.as_str() == expected).unwrap();
        assert!(view.is_analysis_report);
        assert_eq!(view.analysis_report, None);
    }

    let lines = warns.0.lock().unwrap().clone();
    assert_eq!(
        lines.len(),
        4,
        "expected 4 warn events (corrupt, scalar, malformed, old_good_new_bad), got {lines:?}"
    );
    for expected_id in [&corrupt.id, &scalar.id, &malformed.id, &old_good_new_bad.id] {
        assert!(
            lines.iter().any(|l| l.contains(expected_id.as_str())),
            "expected warn logging item id {expected_id}, got {lines:?}"
        );
    }
    assert!(
        lines.iter().all(|l| !l.contains(&old_bad_new_good.id)
            && !l.contains("error=")
            && !l.contains("SECRET_")
            && !l.contains("bogus")),
        "warns must only log item id without payload or old skipped row ids: {lines:?}"
    );
}

#[test]
fn emit_analysis_queries_use_links_object_index() {
    let t = fresh();
    let queries = github::analysis_lookup_queries_sql().unwrap();
    let batch_sql = github::latest_analysis_subjects_query_sql(3).unwrap();

    assert!(
        batch_sql.contains("json_valid("),
        "batch subject query must guard json_extract with json_valid: {batch_sql}"
    );
    assert!(
        batch_sql.contains("ROW_NUMBER()"),
        "batch subject query must pick only latest row per item in SQL: {batch_sql}"
    );

    t.store
        .fixture_read(|conn| {
            for (name, sql) in &queries {
                let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
                let mut rows = stmt.raw_query();
                let mut details = Vec::new();
                while let Some(r) = rows.next().unwrap() {
                    details.push(r.get::<_, String>(3).unwrap());
                }
                assert!(
                    details.iter().any(|d| d.contains("INDEX links_object")),
                    "{name} must use INDEX links_object, got {details:?}"
                );
                assert!(
                    !details
                        .iter()
                        .any(|d| d.contains("sqlite_autoindex_links_1")
                            || d.starts_with("SCAN links")),
                    "{name} must not scan primary key or table, got {details:?}"
                );
            }

            let mut stmt = conn
                .prepare(&format!("EXPLAIN QUERY PLAN {batch_sql}"))
                .unwrap();
            let mut rows = stmt.raw_query();
            let mut batch_details = Vec::new();
            while let Some(r) = rows.next().unwrap() {
                batch_details.push(r.get::<_, String>(3).unwrap());
            }
            assert!(
                batch_details
                    .iter()
                    .any(|d| d.contains("sqlite_autoindex_links_1")),
                "batch subject window subquery must search primary key index, got {batch_details:?}"
            );
            assert!(
                batch_details
                    .iter()
                    .any(|d| d.contains("INTEGER PRIMARY KEY (rowid=?)")),
                "batch subject outer join must fetch latest props by rowid, got {batch_details:?}"
            );
            assert!(
                !batch_details.iter().any(|d| d.contains("SCAN links")),
                "batch subject query must not full-scan links table, got {batch_details:?}"
            );
            Ok::<_, StoreError>(())
        })
        .unwrap();
}

#[test]
fn batch_hydration_query_count_is_o1_and_matches_single_view() {
    let t = fresh();
    seed_steve_bot(&t.store);
    seed_repo(&t.store, "ghr_batch", true);
    let mut report_ids: Vec<String> = Vec::new();
    for idx in 1..=12_i64 {
        let state = if idx % 3 == 0 { "closed" } else { "open" };
        upsert_pr_row(&t.store, "ghr_batch", idx, state, false, HEAD_1);
        let item = create_completed_item(&t.store, &format!("Batch PR #{idx}"), false);
        let subj = github::AnalysisSubject {
            kind: AnalysisReportKind::PrReview,
            repo_id: "ghr_batch".into(),
            number: idx,
            head: Some(HEAD_1.into()),
            base: Some(BASE_SHA.into()),
        };
        link_analysis(&t.store, &item.id, &subj, &format!("ev_batch_{idx}"));
        if idx == 1 {
            // Seed a second historical push row earlier than `ev_batch_1` to cover multi-row S1 history.
            let old_subj = github::AnalysisSubject {
                head: Some(HEAD_2.into()),
                ..subj.clone()
            };
            t.store
                .write(|tx| {
                    let mut old_link = NewLink::new(
                        ObjRef::new("item", &item.id),
                        github::ANALYSIS_RESULT_PREDICATE,
                        ObjRef::new("event", "ev_batch_1_old"),
                        "github",
                    );
                    old_link.props = json!({ "subject": old_subj, "report": "Earlier push." });
                    Links(tx).add(WS, &old_link)?;
                    sqlite_writer(tx).execute(
                        "UPDATE links SET created = 1 WHERE workspace_id = ?1 AND subject_id = ?2 AND object_id = 'ev_batch_1_old'",
                        [WS, item.id.as_str()],
                    )?;
                    Ok::<_, StoreError>(())
                })
                .unwrap();
        }

        if idx == 2 || idx == 5 {
            let rev = format!(
                "{}digest{idx}",
                github::analysis_decision_subject_prefix(&item.id, &subj)
            );
            t.store
                .write(|tx| {
                    let d = DecisionRows(tx).open(&NewDecision {
                        workspace_id: WS.into(),
                        kind: "approve".into(),
                        subject_type: github::COMMENT_SUBJECT_TYPE.into(),
                        subject_id: format!("ghp_{idx}"),
                        item_id: Some(item.id.to_string()),
                        session_id: None,
                        question: "Allow?".into(),
                        question_template: None,
                        draft: Some("draft".into()),
                        options: Some(vec!["yes".into(), "no".into()]),
                        requested_by: github::ANALYSIS_APPROVAL_ACTOR.into(),
                        source: Some(DecisionSource::Revision { revision: rev }),
                        wait: None,
                    })?;
                    let choice = if idx == 2 { "no" } else { "yes" };
                    DecisionRows(tx).apply(
                        &d,
                        decision_repo::DecisionChange::Resolve,
                        &json!({"choice": choice}),
                        None,
                    )?;
                    if idx == 5 {
                        github::insert_effect(tx, WS, &d.id, "comment", 1_000)?;
                    }
                    Ok::<_, StoreError>(())
                })
                .unwrap();
        }
        report_ids.push(item.id);
    }

    // Compare batch item_views projection against single-item analysis_report_view.
    let batch_views = t
        .store
        .read(|c| c.item_views().of(WS, &report_ids))
        .unwrap();
    assert_eq!(batch_views.len(), report_ids.len());
    for view in &batch_views {
        let single = t
            .store
            .read(|c| github::analysis_report_view(c, WS, view.id.as_str(), None))
            .unwrap();
        assert_eq!(view.analysis_report, single, "mismatch for {}", view.id);
    }

    let measure = |subset: &[String]| -> usize {
        let refs: Vec<(&str, &str)> = subset.iter().map(|id| (WS, id.as_str())).collect();
        let (batch, queries) = steve_store::count_queries(|| {
            t.store
                .read(|c| github::analysis_report_views_batch(c, &refs))
                .unwrap()
        });
        assert_eq!(batch.len(), subset.len());
        queries
    };

    let q_one = measure(&report_ids[..1]);
    let q_six = measure(&report_ids[..6]);
    let q_twelve = measure(&report_ids);
    assert!(
        (1..=6).contains(&q_one) && q_six <= 6 && q_twelve <= 6,
        "expected 1..=6 executed queries per batch hydration, got 1={q_one} 6={q_six} 12={q_twelve}"
    );
    assert_eq!(
        q_six, q_twelve,
        "executed query count must remain constant when scaling from 6 ({q_six}) to 12 ({q_twelve}) items"
    );
}
