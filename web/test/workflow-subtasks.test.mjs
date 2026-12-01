import assert from "node:assert/strict"
import { test } from "node:test"
import { buildWorkflowSubtaskModels } from "../src/item-workbench/workflow-subtasks-model.ts"
import { partitionFoldableSubtasks } from "../src/components/subtask-display.ts"

const labels = {
  botName: (id) => ({ dev: "开发 Bot", reviewer: "复核 Bot" }[id] ?? id),
  unassigned: "待派发",
  reviewTag: "复核",
  reviewApproved: "已通过",
  reviewRejected: "未通过",
  attemptRetry: (n) => `第 ${n} 次`,
  planProgress: (done, total) => `计划 ${done}/${total}`,
  waitingStatus: "等待中",
  callStatus: {
    queued: "排队中",
    dispatched: "执行中",
    completed: "已完成",
    failed: "已失败",
    cancelled: "已取消",
  },
}

test("buildWorkflowSubtaskModels maps who, live/fallback progress, review outcome, retries, and click-through id", () => {
  const now = 1_700_000_500_000
  const run = {
    id: "wf_run_1",
    parent_item_id: "ST-10",
    parent_cycle: 1,
    goal_version: 1,
    status: "running",
    active_script_version: 1,
    run_revision: 3,
    single_session_override: false,
    cycle_attempts_used: 3,
    cycle_attempts_limit: 8,
    script_versions_used: 1,
    script_versions_limit: 4,
    review_gate: { status: "blocked", reason: { code: "active_work_remaining" } },
    created_at: now - 500_000,
    updated_at: now,
    calls: [
      {
        id: "c_work",
        phase: "implement",
        title: "并行子任务 A",
        prompt_preview: "实现重试队列",
        occurrence: 1,
        is_review: false,
        status: "dispatched",
        created_at: now - 300_000,
        updated_at: now,
      },
      {
        id: "c_retry",
        phase: "verify",
        title: "并行子任务 B",
        prompt_preview: "补充基准测试",
        occurrence: 1,
        is_review: false,
        status: "failed",
        created_at: now - 200_000,
        updated_at: now - 20_000,
      },
      {
        id: "c_rev",
        phase: "review",
        title: "独立终审",
        prompt_preview: "检查 diff 与回归",
        occurrence: 1,
        is_review: true,
        status: "completed",
        result_preview: "结构严谨，回归通过",
        review_approved: true,
        created_at: now - 150_000,
        updated_at: now - 10_000,
      },
      {
        id: "c_wait",
        phase: "ship",
        title: "后续汇总",
        prompt_preview: "等待前面完成后打包",
        occurrence: 1,
        is_review: false,
        status: "queued",
        created_at: now - 50_000,
        updated_at: now,
      },
    ],
    attempts: [
      {
        id: "a_1",
        call_id: "c_work",
        attempt_no: 1,
        child_item_id: "ST-11",
        child_title: "子项 11",
        child_progress: "旧快照进展",
        child_plan_done: 1,
        child_plan_total: 4,
        child_sessions: [],
        bot_id: "dev",
        harness: "claude-code",
        model: "claude-opus-4-6",
        status: "dispatched",
        created_at: now - 250_000,
      },
      {
        id: "a_2a",
        call_id: "c_retry",
        attempt_no: 1,
        child_item_id: "ST-12",
        child_sessions: [],
        bot_id: "dev",
        status: "failed",
        error_code: "timeout",
        error_message: "首次执行超时",
        created_at: now - 190_000,
        settled_at: now - 100_000,
      },
      {
        id: "a_2b",
        call_id: "c_retry",
        attempt_no: 2,
        child_item_id: "ST-13",
        child_sessions: [],
        bot_id: "dev",
        harness: "codex",
        status: "failed",
        error_code: "test_failed",
        error_message: "边界测试断言失败",
        created_at: now - 90_000,
        settled_at: now - 20_000,
      },
      {
        id: "a_rev",
        call_id: "c_rev",
        attempt_no: 1,
        child_item_id: "ST-14",
        child_sessions: [],
        bot_id: "reviewer",
        harness: "codex",
        model: "gpt-5.4",
        status: "succeeded",
        created_at: now - 140_000,
        settled_at: now - 10_000,
      },
    ],
  }

  // Live SSE store updates for ST-11 override backend snapshot progress & plan ratio.
  const models = buildWorkflowSubtaskModels(
    run,
    (childId) =>
      childId === "ST-11"
        ? {
            title: "实时标题",
            botId: "dev",
            st: "run",
            progress: "正在运行 SSE 实时进度测试",
            planDone: 3,
            planTotal: 4,
          }
        : undefined,
    labels,
    now,
  )

  assert.equal(models.length, 4)

  const work = models[0]
  assert.equal(work.callId, "c_work")
  assert.equal(work.childItemId, "ST-11")
  assert.equal(work.whoLabel, "开发 Bot")
  assert.equal(work.model, "claude-opus-4-6")
  assert.equal(work.approach, "开发 Bot · implement")
  assert.equal(work.status, "running")
  assert.equal(work.progress, 0.75)
  assert.equal(work.stepText, "正在运行 SSE 实时进度测试")
  assert.equal(work.durationMs, 250_000)

  const retried = models[1]
  assert.equal(retried.status, "failed")
  assert.equal(retried.progress, undefined)
  assert.equal(retried.childItemId, "ST-13")
  assert.equal(retried.attemptCount, 2)
  assert.equal(retried.approach, "开发 Bot · verify · 第 2 次")
  assert.equal(retried.noteText, "边界测试断言失败")
  assert.equal(retried.durationMs, 70_000)

  const rev = models[2]
  assert.equal(rev.status, "done")
  assert.equal(rev.progress, 1)
  assert.equal(rev.whoLabel, "复核 Bot")
  assert.equal(rev.approach, "复核 Bot · 复核")
  assert.equal(rev.reviewApproved, true)
  assert.equal(rev.noteText, "已通过 · 结构严谨，回归通过")

  const queued = models[3]
  assert.equal(queued.status, "queued")
  assert.equal(queued.progress, 0)
  assert.equal(queued.childItemId, null)
  assert.equal(queued.whoLabel, "")
  assert.equal(queued.approach, "ship")
  assert.equal(queued.noteText, "等待前面完成后打包")
})

test("buildWorkflowSubtaskModels marks waiting child, rejected review, and prioritizes attempt.bot_id over liveChild.botId", () => {
  const run = {
    id: "wf_run_2",
    parent_item_id: "ST-20",
    parent_cycle: 1,
    goal_version: 1,
    status: "paused",
    active_script_version: 1,
    run_revision: 1,
    single_session_override: false,
    cycle_attempts_used: 2,
    cycle_attempts_limit: 8,
    script_versions_used: 1,
    script_versions_limit: 4,
    review_gate: { status: "blocked", reason: { code: "not_approved" } },
    created_at: 1000,
    updated_at: 2000,
    calls: [
      {
        id: "c_block",
        prompt_preview: "等待审批的子任务",
        occurrence: 1,
        is_review: false,
        status: "dispatched",
        created_at: 1000,
        updated_at: 2000,
      },
      {
        id: "c_rev_no",
        title: "终审复核",
        prompt_preview: "Review changes",
        occurrence: 1,
        is_review: true,
        status: "completed",
        review_approved: false,
        result_preview: "发现 2 处阻断问题",
        created_at: 1500,
        updated_at: 2000,
      },
      {
        id: "c_run_no_plan",
        title: "无计划运行中任务",
        prompt_preview: "跑全量集成",
        occurrence: 1,
        is_review: false,
        status: "dispatched",
        created_at: 1600,
        updated_at: 2000,
      },
    ],
    attempts: [
      {
        id: "a_b",
        call_id: "c_block",
        attempt_no: 1,
        child_item_id: "ST-21",
        child_title: "子项 21",
        child_plan_done: 1,
        child_plan_total: 2,
        child_sessions: [],
        status: "blocked",
        created_at: 1000,
      },
      {
        id: "a_r",
        call_id: "c_rev_no",
        attempt_no: 1,
        child_item_id: "ST-22",
        child_sessions: [],
        bot_id: "reviewer",
        status: "succeeded",
        created_at: 1500,
        settled_at: 2000,
      },
      {
        id: "a_np",
        call_id: "c_run_no_plan",
        attempt_no: 1,
        child_item_id: "ST-23",
        child_sessions: [],
        bot_id: "dev",
        status: "dispatched",
        created_at: 1600,
      },
    ],
  }

  // Simulate wire live-item defaults (planDone: 0, planTotal: 0) alongside snapshot plan (1/2),
  // plus mismatched liveChild.botId ("dev") on a review child whose attempt.bot_id is "reviewer".
  const models = buildWorkflowSubtaskModels(
    run,
    (id) =>
      id === "ST-21"
        ? { st: "wait", planDone: 0, planTotal: 0 }
        : id === "ST-22"
          ? { st: "done", botId: "dev" }
          : undefined,
    labels,
    3000,
  )
  assert.equal(models[0].status, "waiting")
  assert.equal(models[0].title, "子项 21")
  assert.equal(models[0].stepText, "计划 1/2")
  assert.equal(models[0].progress, 0.5)
  assert.equal(models[0].noteText, "计划 1/2")
  assert.equal(models[1].status, "rejected")
  assert.equal(models[1].progress, undefined)
  assert.equal(models[1].whoLabel, "复核 Bot")
  assert.equal(models[1].noteText, "发现 2 处阻断问题")
  assert.equal(models[1].reviewApproved, false)
  assert.equal(models[2].status, "running")
  assert.equal(models[2].progress, undefined)
})

test("buildWorkflowSubtaskModels propagates childSessions for nested two-layer display and folds >3 completed items", () => {
  const now = 1_700_000_900_000
  const calls = []
  const attempts = []
  for (let i = 1; i <= 5; i++) {
    const callId = `c_${i}`
    const childId = `ST-C${i}`
    const isActive = i === 5
    calls.push({
      id: callId,
      phase: "work",
      title: `子模块 ${i}`,
      prompt_preview: `任务 ${i}`,
      occurrence: 1,
      is_review: false,
      status: isActive ? "dispatched" : "completed",
      result_preview: isActive ? undefined : `完成 ${i}`,
      created_at: now - (6 - i) * 1000,
      updated_at: now,
    })
    attempts.push({
      id: `a_${i}`,
      call_id: callId,
      attempt_no: 1,
      child_item_id: childId,
      bot_id: "dev",
      status: isActive ? "dispatched" : "succeeded",
      created_at: now - (6 - i) * 1000,
      settled_at: isActive ? undefined : now - 100,
      child_sessions: isActive
        ? [
            {
              session_id: "ses_child_active",
              title: "子项会话",
              status: "running",
              harness: "codex",
              subtasks: [
                {
                  id: "sub_in_child",
                  origin: "subagent",
                  status: "running",
                  title: "Analyze module diff",
                  can_cancel: false,
                  usage: { input: 800, output: 120 },
                },
              ],
            },
          ]
        : [],
    })
  }
  const run = {
    id: "wf_fold",
    parent_item_id: "ST-PARENT",
    parent_cycle: 1,
    goal_version: 1,
    status: "running",
    active_script_version: 1,
    run_revision: 1,
    single_session_override: false,
    cycle_attempts_used: 5,
    cycle_attempts_limit: 10,
    script_versions_used: 1,
    script_versions_limit: 4,
    review_gate: { status: "not_required" },
    created_at: now - 10_000,
    updated_at: now,
    calls,
    attempts,
  }
  const models = buildWorkflowSubtaskModels(run, () => undefined, labels, now)
  assert.equal(models.length, 5)
  assert.equal(models[4].childSessions.length, 1)
  assert.equal(models[4].childSessions[0].subtasks[0].id, "sub_in_child")
  assert.equal(models[4].childSessions[0].subtasks[0].usage?.input, 800)

  const folded = partitionFoldableSubtasks(models, (m) => m.status, false)
  assert.equal(folded.hiddenCount, 1)
  assert.deepEqual(folded.visible.map((m) => m.callId), ["c_2", "c_3", "c_4", "c_5"])
})
