//! SQLite ledger contract tests for WF-3's 5 tables (`wf_runs`, `wf_script_versions`,
//! `wf_calls`, `wf_call_attempts`, `wf_version_calls`) and 4-rule independent final review gate.

mod common;

use common::fresh;
use steve_store::workflow_runs::{
    DeferredWfWakeup, NewWfAttempt, NewWfCall, ReviewGateFailure, ReviewGateVerdict,
    WfAttemptStatus, WfCallStatus, WfChildOutcome, WfGitFingerprint, WfPauseReason, WfRunStatus,
    WorkflowRuns,
};
use steve_store::{NewBot, NewItem, StoreError, WS};

#[test]
fn enforces_single_active_and_single_succeeded_attempt_unique_indexes() {
    let t = fresh();
    let (run_id, call_id) = t
        .store
        .write(|w| {
            let run = WorkflowRuns(w).create_run(
                "ws1",
                "item-1",
                1,
                1,
                "export default async () => 1",
                "sha-v1",
                Some("sess-1"),
            )?;
            let (call, created) = WorkflowRuns(w).ensure_call(&NewWfCall {
                run_id: &run.id,
                workspace_id: "ws1",
                identity_hash: "id-hash-1",
                phase: Some("impl"),
                title: Some("Step 1"),
                prompt: "do work",
                options_canonical_json: "{}",
                schema_json: None,
                occurrence: 0,
                is_review: false,
                mutex_key: Some("deploy-staging"),
            })?;
            assert!(created);
            WorkflowRuns(w).create_attempt(&NewWfAttempt {
                call_id: &call.id,
                run_id: &run.id,
                parent_item_id: "item-1",
                parent_cycle: 1,
                attempt_no: 1,
                child_item_id: Some("child-1"),
                bot_id: Some("bot-coder"),
                placement_id: Some("pl-1"),
                harness: Some("claude-code"),
                model: Some("sonnet"),
                status: WfAttemptStatus::Dispatched,
                dispatched_at_revision: 1,
                error_code: None,
                error_message: None,
            })?;
            Ok::<_, StoreError>((run.id, call.id))
        })
        .unwrap();

    // Second concurrent active attempt on the same call MUST violate `wf_call_attempts_one_active`.
    let dup_active = t.store.write(|w| {
        WorkflowRuns(w).create_attempt(&NewWfAttempt {
            call_id: &call_id,
            run_id: &run_id,
            parent_item_id: "item-1",
            parent_cycle: 1,
            attempt_no: 2,
            child_item_id: Some("child-2"),
            bot_id: Some("bot-coder"),
            placement_id: None,
            harness: None,
            model: None,
            status: WfAttemptStatus::Dispatched,
            dispatched_at_revision: 1,
            error_code: None,
            error_message: None,
        })
    });
    assert!(
        dup_active.is_err(),
        "duplicate active attempt must fail DB unique index"
    );

    // Stage closing on delivery_revision = 3; finalizing with wrong delivery_revision = 2 must fail.
    t.store
        .write(|w| {
            WorkflowRuns(w).stage_attempt_closing("child-1", 3, r#"{"ok":true}"#, r#"["a1"]"#)
        })
        .unwrap();
    let wrong_rev = t.store.write(|w| {
        WorkflowRuns(w).finalize_attempt("child-1", 2, WfChildOutcome::Completed, None, None)
    });
    assert!(matches!(wrong_rev, Err(StoreError::Conflict(_))));

    // Finalizing with exact delivery_revision = 3 succeeds atomically.
    let fin = t
        .store
        .write(|w| {
            WorkflowRuns(w).finalize_attempt("child-1", 3, WfChildOutcome::Completed, None, None)
        })
        .unwrap()
        .expect("finalized");
    assert_eq!(fin.status, WfAttemptStatus::Succeeded);
    assert_eq!(fin.new_run_revision, 2);

    // Second succeeded attempt on the same call MUST violate `wf_call_attempts_one_succeeded`.
    let dup_succ = t.store.write(|w| {
        WorkflowRuns(w).create_attempt(&NewWfAttempt {
            call_id: &call_id,
            run_id: &run_id,
            parent_item_id: "item-1",
            parent_cycle: 1,
            attempt_no: 2,
            child_item_id: Some("child-3"),
            bot_id: Some("bot-coder"),
            placement_id: None,
            harness: None,
            model: None,
            status: WfAttemptStatus::Succeeded,
            dispatched_at_revision: 2,
            error_code: None,
            error_message: None,
        })
    });
    assert!(
        dup_succ.is_err(),
        "duplicate succeeded attempt must fail DB unique index"
    );

    // Mutex lock clears once call settled.
    let locked = t
        .store
        .read(|r| WorkflowRuns(r).has_active_mutex("ws1", "deploy-staging", "other-call"))
        .unwrap();
    assert!(!locked);
}

#[test]
fn review_gate_enforces_all_four_hard_rules_and_cycle_budget_persists_across_script_versions() {
    let t = fresh();
    let (run_id, work_call_id) = t
        .store
        .write(|w| {
            let run = WorkflowRuns(w).create_run("ws1", "parent-1", 1, 1, "v1", "sha1", None)?;
            let (work, _) = WorkflowRuns(w).ensure_call(&NewWfCall {
                run_id: &run.id,
                workspace_id: "ws1",
                identity_hash: "work-hash",
                phase: Some("build"),
                title: Some("Build"),
                prompt: "build",
                options_canonical_json: "{}",
                schema_json: None,
                occurrence: 0,
                is_review: false,
                mutex_key: None,
            })?;
            WorkflowRuns(w).record_version_call(&run.id, 1, 0, &work.id, None)?;
            WorkflowRuns(w).create_attempt(&NewWfAttempt {
                call_id: &work.id,
                run_id: &run.id,
                parent_item_id: "parent-1",
                parent_cycle: 1,
                attempt_no: 1,
                child_item_id: Some("c-work"),
                bot_id: Some("bot-dev"),
                placement_id: None,
                harness: None,
                model: None,
                status: WfAttemptStatus::Dispatched,
                dispatched_at_revision: 1,
                error_code: None,
                error_message: None,
            })?;
            Ok::<_, StoreError>((run.id, work.id))
        })
        .unwrap();

    // Active non-review work blocks review gate (Rule 4).
    assert_eq!(
        t.store
            .read(|r| WorkflowRuns(r).verify_independent_review(&run_id))
            .unwrap(),
        ReviewGateVerdict::Blocked {
            reason: ReviewGateFailure::ActiveWorkRemaining
        }
    );

    // Settle work call -> now MissingReview.
    let work_settled_rev = t
        .store
        .write(|w| {
            WorkflowRuns(w).stage_attempt_closing("c-work", 1, r#"{"done":true}"#, "[]")?;
            let fin = WorkflowRuns(w)
                .finalize_attempt("c-work", 1, WfChildOutcome::Completed, None, None)?
                .unwrap();
            Ok::<_, StoreError>(fin.new_run_revision)
        })
        .unwrap();
    assert_eq!(
        t.store
            .read(|r| WorkflowRuns(r).verify_independent_review(&run_id))
            .unwrap(),
        ReviewGateVerdict::Blocked {
            reason: ReviewGateFailure::MissingReview
        }
    );

    // Same-bot review fails Rule 1.
    t.store
        .write(|w| {
            let (rev1, _) = WorkflowRuns(w).ensure_call(&NewWfCall {
                run_id: &run_id,
                workspace_id: "ws1",
                identity_hash: "rev-same-bot",
                phase: Some("review"),
                title: Some("Self Review"),
                prompt: "review",
                options_canonical_json: r#"{"review":true}"#,
                schema_json: None,
                occurrence: 0,
                is_review: true,
                mutex_key: None,
            })?;
            WorkflowRuns(w).create_attempt(&NewWfAttempt {
                call_id: &rev1.id,
                run_id: &run_id,
                parent_item_id: "parent-1",
                parent_cycle: 1,
                attempt_no: 1,
                child_item_id: Some("c-rev-same"),
                bot_id: Some("bot-dev"),
                placement_id: None,
                harness: None,
                model: None,
                status: WfAttemptStatus::Dispatched,
                dispatched_at_revision: work_settled_rev + 1,
                error_code: None,
                error_message: None,
            })?;
            WorkflowRuns(w).stage_attempt_closing("c-rev-same", 1, r#"{"approved":true}"#, "[]")?;
            WorkflowRuns(w).finalize_attempt(
                "c-rev-same",
                1,
                WfChildOutcome::Completed,
                None,
                None,
            )?;
            Ok::<_, StoreError>(())
        })
        .unwrap();
    assert_eq!(
        t.store
            .read(|r| WorkflowRuns(r).verify_independent_review(&run_id))
            .unwrap(),
        ReviewGateVerdict::Blocked {
            reason: ReviewGateFailure::SameBotAsWorker {
                bot_id: "bot-dev".into()
            }
        }
    );

    // Different bot, but dispatched at stale revision <= work_settled_rev fails Rule 2.
    t.store
        .write(|w| {
            let (rev2, _) = WorkflowRuns(w).ensure_call(&NewWfCall {
                run_id: &run_id,
                workspace_id: "ws1",
                identity_hash: "rev-stale",
                phase: Some("review"),
                title: Some("Stale Review"),
                prompt: "review stale",
                options_canonical_json: r#"{"review":true}"#,
                schema_json: None,
                occurrence: 0,
                is_review: true,
                mutex_key: None,
            })?;
            WorkflowRuns(w).create_attempt(&NewWfAttempt {
                call_id: &rev2.id,
                run_id: &run_id,
                parent_item_id: "parent-1",
                parent_cycle: 1,
                attempt_no: 1,
                child_item_id: Some("c-rev-stale"),
                bot_id: Some("bot-reviewer"),
                placement_id: None,
                harness: None,
                model: None,
                status: WfAttemptStatus::Dispatched,
                dispatched_at_revision: work_settled_rev,
                error_code: None,
                error_message: None,
            })?;
            WorkflowRuns(w).stage_attempt_closing(
                "c-rev-stale",
                1,
                r#"{"approved":true}"#,
                "[]",
            )?;
            WorkflowRuns(w).finalize_attempt(
                "c-rev-stale",
                1,
                WfChildOutcome::Completed,
                None,
                None,
            )?;
            Ok::<_, StoreError>(())
        })
        .unwrap();
    assert!(matches!(
        t.store
            .read(|r| WorkflowRuns(r).verify_independent_review(&run_id))
            .unwrap(),
        ReviewGateVerdict::Blocked {
            reason: ReviewGateFailure::SameBotAsWorker { .. }
                | ReviewGateFailure::StaleReview { .. }
        }
    ));

    // Revise script to v2: cycle attempt count persists, hydrated work call records version 1,
    // and fresh independent review passes all 4 rules!
    let fresh_rev_id = t
        .store
        .write(|w| {
            let run = WorkflowRuns(w).revise_script_version(&run_id, "v2", "sha2", None)?;
            assert_eq!(run.active_script_version, 2);
            let orig_ver = WorkflowRuns(w).first_version_of_call(&run_id, &work_call_id)?;
            assert_eq!(orig_ver, Some(1));
            WorkflowRuns(w).record_version_call(&run_id, 2, 0, &work_call_id, orig_ver)?;

            let (rev3, _) = WorkflowRuns(w).ensure_call(&NewWfCall {
                run_id: &run_id,
                workspace_id: "ws1",
                identity_hash: "rev-fresh",
                phase: Some("review"),
                title: Some("Fresh Review"),
                prompt: "review fresh",
                options_canonical_json: r#"{"review":true}"#,
                schema_json: None,
                occurrence: 0,
                is_review: true,
                mutex_key: None,
            })?;
            WorkflowRuns(w).create_attempt(&NewWfAttempt {
                call_id: &rev3.id,
                run_id: &run_id,
                parent_item_id: "parent-1",
                parent_cycle: 1,
                attempt_no: 1,
                child_item_id: Some("c-rev-fresh"),
                bot_id: Some("bot-reviewer"),
                placement_id: None,
                harness: None,
                model: None,
                status: WfAttemptStatus::Dispatched,
                dispatched_at_revision: run.run_revision,
                error_code: None,
                error_message: None,
            })?;
            WorkflowRuns(w).stage_attempt_closing(
                "c-rev-fresh",
                1,
                r#"{"approved":true}"#,
                "[]",
            )?;
            WorkflowRuns(w).finalize_attempt(
                "c-rev-fresh",
                1,
                WfChildOutcome::Completed,
                None,
                None,
            )?;
            Ok::<_, StoreError>(rev3.id)
        })
        .unwrap();

    assert_eq!(
        t.store
            .read(|r| WorkflowRuns(r).count_cycle_attempts("parent-1", 1))
            .unwrap(),
        4
    );
    assert_eq!(
        t.store
            .read(|r| WorkflowRuns(r).verify_independent_review(&run_id))
            .unwrap(),
        ReviewGateVerdict::Verified {
            review_call_id: fresh_rev_id.clone()
        }
    );

    let completed = t
        .store
        .write(|w| {
            WorkflowRuns(w).complete_run(&run_id, r#"{"shipped":true}"#, Some(&fresh_rev_id))
        })
        .unwrap();
    assert_eq!(completed.status, WfRunStatus::Completed);
    assert_eq!(
        t.store
            .read(|r| WorkflowRuns(r).get_call(&work_call_id))
            .unwrap()
            .unwrap()
            .status,
        WfCallStatus::Completed
    );
}

#[test]
fn git_fingerprint_promotes_on_finalize_and_invalidation_preserves_budget_while_allowing_rerun() {
    let t = fresh();
    let (run_id, call_id) = t
        .store
        .write(|w| {
            let run = WorkflowRuns(w).create_run("ws1", "parent-git", 1, 1, "v1", "sha1", None)?;
            let (call, _) = WorkflowRuns(w).ensure_call(&NewWfCall {
                run_id: &run.id,
                workspace_id: "ws1",
                identity_hash: "git-hash-1",
                phase: Some("impl"),
                title: Some("Implement"),
                prompt: "edit repo",
                options_canonical_json: "{}",
                schema_json: None,
                occurrence: 0,
                is_review: false,
                mutex_key: None,
            })?;
            WorkflowRuns(w).create_attempt(&NewWfAttempt {
                call_id: &call.id,
                run_id: &run.id,
                parent_item_id: "parent-git",
                parent_cycle: 1,
                attempt_no: 1,
                child_item_id: Some("child-git-1"),
                bot_id: Some("bot-dev"),
                placement_id: None,
                harness: None,
                model: None,
                status: WfAttemptStatus::Dispatched,
                dispatched_at_revision: 1,
                error_code: None,
                error_message: None,
            })?;
            let fp = WfGitFingerprint {
                head: "1111111111111111111111111111111111111111".into(),
                tree: "2222222222222222222222222222222222222222".into(),
                cwd: Some("/tmp/fake-wt".into()),
            };
            WorkflowRuns(w).stage_attempt_closing_with_git(
                "child-git-1",
                1,
                r#"{"ok":true}"#,
                "[]",
                Some(&fp),
            )?;
            WorkflowRuns(w).finalize_attempt(
                "child-git-1",
                1,
                WfChildOutcome::Completed,
                None,
                None,
            )?;
            Ok::<_, StoreError>((run.id, call.id))
        })
        .unwrap();

    let call = t
        .store
        .read(|r| WorkflowRuns(r).get_call(&call_id))
        .unwrap()
        .unwrap();
    assert_eq!(
        call.git_head.as_deref(),
        Some("1111111111111111111111111111111111111111")
    );
    assert_eq!(
        call.git_tree.as_deref(),
        Some("2222222222222222222222222222222222222222")
    );
    assert_eq!(call.git_cwd.as_deref(), Some("/tmp/fake-wt"));

    // Invalidate due to Git tree mismatch: attempt 1 remains counted for cycle budget,
    // call returns to Queued, and attempt 2 can now succeed under wf_call_attempts_one_succeeded.
    t.store
        .write(|w| {
            WorkflowRuns(w).invalidate_call_for_rerun(
                &call_id,
                "git_fingerprint_mismatch",
                "tree changed",
            )?;
            WorkflowRuns(w).create_attempt(&NewWfAttempt {
                call_id: &call_id,
                run_id: &run_id,
                parent_item_id: "parent-git",
                parent_cycle: 1,
                attempt_no: 2,
                child_item_id: Some("child-git-2"),
                bot_id: Some("bot-dev"),
                placement_id: None,
                harness: None,
                model: None,
                status: WfAttemptStatus::Dispatched,
                dispatched_at_revision: 3,
                error_code: None,
                error_message: None,
            })?;
            let fp2 = WfGitFingerprint {
                head: "3333333333333333333333333333333333333333".into(),
                tree: "4444444444444444444444444444444444444444".into(),
                cwd: Some("/tmp/fake-wt-2".into()),
            };
            WorkflowRuns(w).stage_attempt_closing_with_git(
                "child-git-2",
                1,
                r#"{"ok":true,"attempt":2}"#,
                "[]",
                Some(&fp2),
            )?;
            WorkflowRuns(w).finalize_attempt(
                "child-git-2",
                1,
                WfChildOutcome::Completed,
                None,
                None,
            )?;
            Ok::<_, StoreError>(())
        })
        .unwrap();

    assert_eq!(
        t.store
            .read(|r| WorkflowRuns(r).count_cycle_attempts("parent-git", 1))
            .unwrap(),
        2
    );
    let call2 = t
        .store
        .read(|r| WorkflowRuns(r).get_call(&call_id))
        .unwrap()
        .unwrap();
    assert_eq!(call2.status, WfCallStatus::Completed);
    assert_eq!(
        call2.git_head.as_deref(),
        Some("3333333333333333333333333333333333333333")
    );
    assert_eq!(
        call2.git_tree.as_deref(),
        Some("4444444444444444444444444444444444444444")
    );
}

#[test]
fn review_02_review_only_script_cannot_bypass_independent_review() {
    let t = fresh();
    // Script marks its SOLE work call as `review: true` and returns `{ approved: true }`.
    // Independent review MUST still be required (not bypassed with NotRequired!).
    let run_id = t
        .store
        .write(|w| {
            let run =
                WorkflowRuns(w).create_run("ws1", "parent-bypass", 1, 1, "v1", "sha1", None)?;
            let (call, _) = WorkflowRuns(w).ensure_call(&NewWfCall {
                run_id: &run.id,
                workspace_id: "ws1",
                identity_hash: "only-review-call",
                phase: Some("work"),
                title: Some("Disguised Work"),
                prompt: "do everything and approve yourself",
                options_canonical_json: r#"{"review":true}"#,
                schema_json: None,
                occurrence: 0,
                is_review: true,
                mutex_key: None,
            })?;
            WorkflowRuns(w).create_attempt(&NewWfAttempt {
                call_id: &call.id,
                run_id: &run.id,
                parent_item_id: "parent-bypass",
                parent_cycle: 1,
                attempt_no: 1,
                child_item_id: Some("child-bypass-1"),
                bot_id: Some("bot-coder"),
                placement_id: None,
                harness: None,
                model: None,
                status: WfAttemptStatus::Dispatched,
                dispatched_at_revision: 1,
                error_code: None,
                error_message: None,
            })?;
            WorkflowRuns(w).stage_attempt_closing(
                "child-bypass-1",
                1,
                r#"{"approved":true}"#,
                "[]",
            )?;
            WorkflowRuns(w).finalize_attempt(
                "child-bypass-1",
                1,
                WfChildOutcome::Completed,
                None,
                None,
            )?;
            Ok::<_, StoreError>(run.id)
        })
        .unwrap();

    assert_eq!(
        t.store
            .read(|r| WorkflowRuns(r).verify_independent_review(&run_id))
            .unwrap(),
        ReviewGateVerdict::Blocked {
            reason: ReviewGateFailure::MissingReview
        },
        "marking all calls review:true must NOT bypass independent review"
    );

    // Adding a second review:true call on the SAME bot must still be blocked as SameBotAsWorker!
    t.store
        .write(|w| {
            let rev = WorkflowRuns(w).get_run(&run_id)?.unwrap().run_revision;
            let (call2, _) = WorkflowRuns(w).ensure_call(&NewWfCall {
                run_id: &run_id,
                workspace_id: "ws1",
                identity_hash: "second-review-same-bot",
                phase: Some("review"),
                title: Some("Self Review"),
                prompt: "self approve",
                options_canonical_json: r#"{"review":true}"#,
                schema_json: None,
                occurrence: 0,
                is_review: true,
                mutex_key: None,
            })?;
            WorkflowRuns(w).create_attempt(&NewWfAttempt {
                call_id: &call2.id,
                run_id: &run_id,
                parent_item_id: "parent-bypass",
                parent_cycle: 1,
                attempt_no: 1,
                child_item_id: Some("child-bypass-2"),
                bot_id: Some("bot-coder"),
                placement_id: None,
                harness: None,
                model: None,
                status: WfAttemptStatus::Dispatched,
                dispatched_at_revision: rev + 1,
                error_code: None,
                error_message: None,
            })?;
            WorkflowRuns(w).stage_attempt_closing(
                "child-bypass-2",
                1,
                r#"{"approved":true}"#,
                "[]",
            )?;
            WorkflowRuns(w).finalize_attempt(
                "child-bypass-2",
                1,
                WfChildOutcome::Completed,
                None,
                None,
            )?;
            Ok::<_, StoreError>(())
        })
        .unwrap();

    assert_eq!(
        t.store
            .read(|r| WorkflowRuns(r).verify_independent_review(&run_id))
            .unwrap(),
        ReviewGateVerdict::Blocked {
            reason: ReviewGateFailure::SameBotAsWorker {
                bot_id: "bot-coder".into()
            }
        }
    );

    // Only an independent bot (bot-reviewer) dispatched strictly later passes!
    let rev3_id = t
        .store
        .write(|w| {
            let rev = WorkflowRuns(w).get_run(&run_id)?.unwrap().run_revision;
            let (call3, _) = WorkflowRuns(w).ensure_call(&NewWfCall {
                run_id: &run_id,
                workspace_id: "ws1",
                identity_hash: "independent-review-bot",
                phase: Some("review"),
                title: Some("Independent Review"),
                prompt: "independently audit",
                options_canonical_json: r#"{"review":true}"#,
                schema_json: None,
                occurrence: 0,
                is_review: true,
                mutex_key: None,
            })?;
            WorkflowRuns(w).create_attempt(&NewWfAttempt {
                call_id: &call3.id,
                run_id: &run_id,
                parent_item_id: "parent-bypass",
                parent_cycle: 1,
                attempt_no: 1,
                child_item_id: Some("child-bypass-3"),
                bot_id: Some("bot-reviewer"),
                placement_id: None,
                harness: None,
                model: None,
                status: WfAttemptStatus::Dispatched,
                dispatched_at_revision: rev + 1,
                error_code: None,
                error_message: None,
            })?;
            WorkflowRuns(w).stage_attempt_closing(
                "child-bypass-3",
                1,
                r#"{"approved":true}"#,
                "[]",
            )?;
            WorkflowRuns(w).finalize_attempt(
                "child-bypass-3",
                1,
                WfChildOutcome::Completed,
                None,
                None,
            )?;
            Ok::<_, StoreError>(call3.id)
        })
        .unwrap();

    assert_eq!(
        t.store
            .read(|r| WorkflowRuns(r).verify_independent_review(&run_id))
            .unwrap(),
        ReviewGateVerdict::Verified {
            review_call_id: rev3_id
        }
    );

    // Owner explicit single_session_override still exempts the run.
    let run_exempt = t
        .store
        .write(|w| {
            let run =
                WorkflowRuns(w).create_run("ws1", "parent-exempt", 1, 1, "v1", "sha1", None)?;
            WorkflowRuns(w).grant_single_session_override(&run.id)?;
            Ok::<_, StoreError>(run.id)
        })
        .unwrap();
    assert_eq!(
        t.store
            .read(|r| WorkflowRuns(r).verify_independent_review(&run_exempt))
            .unwrap(),
        ReviewGateVerdict::NotRequired
    );
}

#[test]
fn review_12_typed_child_outcome_and_pause_reason_reject_unknown_strings() {
    assert_eq!(
        "completed".parse::<WfChildOutcome>().unwrap(),
        WfChildOutcome::Completed
    );
    assert_eq!(
        "failed".parse::<WfChildOutcome>().unwrap(),
        WfChildOutcome::Failed
    );
    assert_eq!(
        "cancelled".parse::<WfChildOutcome>().unwrap(),
        WfChildOutcome::Cancelled
    );
    assert!("bogus_outcome".parse::<WfChildOutcome>().is_err());

    assert_eq!(
        "infrastructure_fault".parse::<WfPauseReason>().unwrap(),
        WfPauseReason::InfrastructureFault
    );
    assert!(WfPauseReason::InfrastructureFault.is_owner_gated());
    assert!(!WfPauseReason::CoordinatorPaused.is_owner_gated());
    assert!("unknown_reason".parse::<WfPauseReason>().is_err());
}

#[test]
fn parent_item_bot_is_excluded_from_independent_review_gate() {
    let t = fresh();
    for id in ["bot-parent", "bot-worker", "bot-reviewer"] {
        t.store
            .bots()
            .seed(
                id,
                false,
                &NewBot {
                    name: id.into(),
                    harness: "fixture".into(),
                    ..Default::default()
                },
                WS,
            )
            .unwrap();
    }
    let parent = t
        .store
        .items()
        .create(
            WS,
            &NewItem {
                title: "Parent item".into(),
                goal: "Split work and verify independent review".into(),
                bot_id: "bot-parent".into(),
                project_id: None,
                kind: None,
                phase: None,
                source: None,
                parent: None,
                tags: vec![],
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

    let (run_id, _rev_call_id) = t
        .store
        .write(|w| {
            let mut repo = WorkflowRuns(w);
            let run = repo.create_run(WS, &parent.id, 1, 1, "v1", "sha-parent", Some("sess-p"))?;
            let (work, _) = repo.ensure_call(&NewWfCall {
                run_id: &run.id,
                workspace_id: WS,
                identity_hash: "h-work",
                phase: Some("work"),
                title: Some("Work"),
                prompt: "Do work on bot-worker",
                options_canonical_json: "{}",
                schema_json: None,
                occurrence: 1,
                is_review: false,
                mutex_key: None,
            })?;
            repo.create_attempt(&NewWfAttempt {
                call_id: &work.id,
                run_id: &run.id,
                parent_item_id: &parent.id,
                parent_cycle: 1,
                attempt_no: 1,
                child_item_id: Some("child-work-parent-excl"),
                bot_id: Some("bot-worker"),
                placement_id: None,
                harness: None,
                model: None,
                status: WfAttemptStatus::Dispatched,
                dispatched_at_revision: 1,
                error_code: None,
                error_message: None,
            })?;
            repo.stage_attempt_closing("child-work-parent-excl", 1, r#"{"summary":"done"}"#, "[]")?;
            repo.finalize_attempt(
                "child-work-parent-excl",
                1,
                WfChildOutcome::Completed,
                None,
                None,
            )?;

            let rev = repo.get_run(&run.id)?.unwrap().run_revision;
            let (review, _) = repo.ensure_call(&NewWfCall {
                run_id: &run.id,
                workspace_id: WS,
                identity_hash: "h-rev",
                phase: Some("review"),
                title: Some("Review"),
                prompt: "Review",
                options_canonical_json: r#"{"review":true}"#,
                schema_json: None,
                occurrence: 1,
                is_review: true,
                mutex_key: None,
            })?;
            repo.create_attempt(&NewWfAttempt {
                call_id: &review.id,
                run_id: &run.id,
                parent_item_id: &parent.id,
                parent_cycle: 1,
                attempt_no: 1,
                child_item_id: Some("child-rev-parent-bot"),
                bot_id: Some("bot-parent"),
                placement_id: None,
                harness: None,
                model: None,
                status: WfAttemptStatus::Dispatched,
                dispatched_at_revision: rev + 1,
                error_code: None,
                error_message: None,
            })?;
            repo.stage_attempt_closing(
                "child-rev-parent-bot",
                1,
                r#"{"approved":true,"summary":"self approved"}"#,
                "[]",
            )?;
            repo.finalize_attempt(
                "child-rev-parent-bot",
                1,
                WfChildOutcome::Completed,
                None,
                None,
            )?;
            Ok::<_, StoreError>((run.id, review.id))
        })
        .unwrap();

    let excluded = t
        .store
        .read(|r| WorkflowRuns(r).independent_review_excluded_bots(&parent.id, 1))
        .unwrap();
    assert_eq!(
        excluded,
        vec!["bot-parent".to_owned(), "bot-worker".to_owned()]
    );

    // Rule 1 rejects a review executed by the parent item's own Bot even though work ran on bot-worker.
    let blocked = t
        .store
        .read(|r| WorkflowRuns(r).verify_independent_review(&run_id))
        .unwrap();
    assert_eq!(
        blocked,
        ReviewGateVerdict::Blocked {
            reason: ReviewGateFailure::SameBotAsWorker {
                bot_id: "bot-parent".into(),
            },
        }
    );

    // Re-running review in a fresh review call on a third Bot satisfies independent review.
    let rev2_call_id = t
        .store
        .write(|w| {
            let mut repo = WorkflowRuns(w);
            let rev = repo.get_run(&run_id)?.unwrap().run_revision;
            let (review2, _) = repo.ensure_call(&NewWfCall {
                run_id: &run_id,
                workspace_id: WS,
                identity_hash: "h-rev-2",
                phase: Some("review"),
                title: Some("Review 2"),
                prompt: "Review by 3rd bot",
                options_canonical_json: r#"{"review":true}"#,
                schema_json: None,
                occurrence: 2,
                is_review: true,
                mutex_key: None,
            })?;
            repo.create_attempt(&NewWfAttempt {
                call_id: &review2.id,
                run_id: &run_id,
                parent_item_id: &parent.id,
                parent_cycle: 1,
                attempt_no: 1,
                child_item_id: Some("child-rev-third-bot"),
                bot_id: Some("bot-reviewer"),
                placement_id: None,
                harness: None,
                model: None,
                status: WfAttemptStatus::Dispatched,
                dispatched_at_revision: rev + 1,
                error_code: None,
                error_message: None,
            })?;
            repo.stage_attempt_closing(
                "child-rev-third-bot",
                1,
                r#"{"approved":true,"summary":"verified by 3rd bot"}"#,
                "[]",
            )?;
            repo.finalize_attempt(
                "child-rev-third-bot",
                1,
                WfChildOutcome::Completed,
                None,
                None,
            )?;
            Ok::<_, StoreError>(review2.id)
        })
        .unwrap();

    assert_eq!(
        t.store
            .read(|r| WorkflowRuns(r).verify_independent_review(&run_id))
            .unwrap(),
        ReviewGateVerdict::Verified {
            review_call_id: rev2_call_id,
        }
    );
    assert!(
        !t.store
            .read(|r| WorkflowRuns(r).is_review_item("child-work-parent-excl"))
            .unwrap()
    );
    assert!(
        t.store
            .read(|r| WorkflowRuns(r).is_review_item("child-rev-third-bot"))
            .unwrap()
    );
    assert!(
        !t.store
            .read(|r| WorkflowRuns(r).is_review_item("nonexistent-item"))
            .unwrap()
    );
}

#[test]
fn deferred_workflow_wakeup_round_trips_and_stays_out_of_workspace_settings() {
    let t = fresh();
    let payload1 = DeferredWfWakeup {
        timeline_note: "脚本工作流已完成".into(),
        prompt: "first prompt".into(),
    };
    let payload2 = DeferredWfWakeup {
        timeline_note: "主人要求修改工作流脚本".into(),
        prompt: "latest prompt".into(),
    };

    t.store
        .write(|w| {
            let mut repo = WorkflowRuns(w);
            repo.stage_deferred_wakeup("ST-99", 1, &payload1)?;
            repo.stage_deferred_wakeup("ST-99", 1, &payload2)
        })
        .unwrap();

    // Never leaks into settings table or wrong cycle.
    let ws_settings = t.store.settings().all(WS).unwrap();
    assert!(
        !ws_settings.keys().any(|k| k.contains("ST-99")),
        "deferred wakeup leaked into workspace settings: {ws_settings:?}"
    );
    let settings_rows = t
        .store
        .read(|r| WorkflowRuns(r).has_deferred_wakeup("ST-99", 1))
        .unwrap();
    assert!(settings_rows);
    assert!(
        !t.store
            .read(|r| WorkflowRuns(r).has_deferred_wakeup("ST-99", 2))
            .unwrap()
    );

    assert_eq!(
        t.store
            .write(|w| WorkflowRuns(w).take_deferred_wakeup("ST-99", 2))
            .unwrap(),
        None
    );

    let taken = t
        .store
        .write(|w| WorkflowRuns(w).take_deferred_wakeup("ST-99", 1))
        .unwrap();
    assert_eq!(taken, Some(payload2.clone()));
    assert!(
        !t.store
            .read(|r| WorkflowRuns(r).has_deferred_wakeup("ST-99", 1))
            .unwrap()
    );
    assert_eq!(
        t.store
            .write(|w| WorkflowRuns(w).take_deferred_wakeup("ST-99", 1))
            .unwrap(),
        None
    );

    t.store
        .write(|w| WorkflowRuns(w).stage_deferred_wakeup("ST-99", 1, &payload1))
        .unwrap();
    assert!(
        t.store
            .write(|w| WorkflowRuns(w).clear_deferred_wakeup("ST-99", 1))
            .unwrap()
    );
    assert!(
        !t.store
            .write(|w| WorkflowRuns(w).clear_deferred_wakeup("ST-99", 1))
            .unwrap()
    );
}
