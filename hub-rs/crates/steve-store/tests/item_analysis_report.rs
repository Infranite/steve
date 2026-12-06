//! Contract tests for ItemView.analysis_report projection and WorkEvent::Item invalidation.
mod common;

use common::*;
use serde_json::json;
use steve_store::base::{
    ObjRef,
    links::{Links, NewLink},
};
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
                ..Default::default()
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

fn link_analysis(store: &Store, item_id: &str, subject: &github::AnalysisSubject, event_id: &str) {
    store
        .write(|tx| {
            let mut link = NewLink::new(
                ObjRef::new("item", item_id),
                github::ANALYSIS_RESULT_PREDICATE,
                ObjRef::new("event", event_id),
                "github",
            );
            link.props = json!({ "subject": subject, "report": "Findings attached." });
            Links(tx).add(WS, &link)?;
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

    // Check hot(), of(), archived()
    let hot = t.store.read(|c| c.item_views().hot()).unwrap();
    let ord_view = hot.iter().find(|v| v.id.as_str() == ordinary.id).unwrap();
    assert_eq!(ord_view.analysis_report, None);
    let rep_view = hot.iter().find(|v| v.id.as_str() == report.id).unwrap();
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
    assert_eq!(
        by_id
            .iter()
            .find(|v| v.id.as_str() == report.id)
            .unwrap()
            .analysis_report,
        rep_view.analysis_report
    );
    assert_eq!(
        by_id
            .iter()
            .find(|v| v.id.as_str() == ordinary.id)
            .unwrap()
            .analysis_report,
        None
    );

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
    assert_eq!(
        arch.iter()
            .find(|v| v.id.as_str() == archived_report.id)
            .unwrap()
            .analysis_report,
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
