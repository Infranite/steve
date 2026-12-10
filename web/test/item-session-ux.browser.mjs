// Verifies the redesigned Item <-> Session UX (#680):
// - Muse live mascot stage on ItemView and single-mascot header on SessionView (zero duplicate mascots)
// - Quiet collapsed summary rail expanding into resizable multi-tab workbench (Plan, Workflow, Git, Outputs, Deps)
// - Confirmation dialogs for all state-changing actions (pause, resume, drop, done, new_cycle):
//   cancel / Escape leaves state untouched with 0 requests; confirm dispatches exact request
// - Explicit closed-item "开新一轮" composer for unarchived done/fail items (NOT dropped/archived)
// - Virtualized long worklog + Item <-> Session round-trip scroll restore + desktop/mobile × light/dark
import assert from "node:assert/strict"
import { mkdir } from "node:fs/promises"
import { decisionView, itemView, sessionView, snapshotViews, viewsResponse } from "./fixtures/wire-views.ts"
import { settle } from "./settle.mjs"

const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright")
const base = process.env.STEVE_TEST_WEB || "http://127.0.0.1:5196"
const shots = process.env.STEVE_TEST_SHOTS
if (shots) await mkdir(shots, { recursive: true })

const browser = await chromium.launch({
  headless: true,
  ...(process.env.PLAYWRIGHT_EXECUTABLE ? { executablePath: process.env.PLAYWRIGHT_EXECUTABLE } : {}),
})

const now = Date.now()
const ws = { id: "default", name: "Acme 研发", description: "", item_prefix: "ST", sort: 0, created: 0 }
const bots = [
  { id: "steve", name: "Steve", role: "工作空间协调者", main: true, harness: "claude-code", model: "claude-opus-4-6", reasoning_effort: null, rules: "", persona: "", proactive: 1, accept_mode: "inherit", perm_mode: "auto", avatar: { color: "#8b7cf6" }, default_project: null, prompt: null, device: null, enabled: true, revision: 1, updated: 0, workspaces: ["default"], memories: 0 },
  { id: "dev", name: "开发 Bot", role: "后端与协议实现", main: false, harness: "claude-code", model: "claude-opus-4-6", reasoning_effort: "high", rules: "", persona: "", proactive: 1, accept_mode: "inherit", perm_mode: "ask", avatar: { color: "#3b82f6" }, default_project: null, prompt: null, device: null, enabled: true, revision: 1, updated: 0, workspaces: ["default"], memories: 0 },
  { id: "qa", name: "复核 Bot", role: "独立复核与回归验证", main: false, harness: "codex", model: "gpt-5.4", reasoning_effort: "high", rules: "", persona: "", proactive: 1, accept_mode: "inherit", perm_mode: "auto", avatar: { color: "#14b8a6" }, default_project: null, prompt: null, device: null, enabled: true, revision: 1, updated: 0, workspaces: ["default"], memories: 0 },
]
const runtimes = [
  { id: "claude-code", name: "Claude Code", ok: true, version: "2.4.1", path: "/usr/local/bin/claude", models: ["claude-opus-4-6"], default_model: "claude-opus-4-6", note: "", modes: ["plan", "ask", "auto"] },
  { id: "codex", name: "Codex", ok: true, version: "0.42.0", path: "/usr/local/bin/codex", models: ["gpt-5.4"], default_model: "gpt-5.4", note: "", modes: ["plan", "ask", "auto"] },
]
const devices = [
  { id: "hub", name: "Studio Workstation", node_id: "local", roles: ["Hub"], connected: true, can_configure: true, revision: 1, os: "macOS", version: "0.14.1", status: "online", max_sessions: 8, seen: now, created: 0 },
]

function buildState() {
  const items = new Map([
    ["ST-40", itemView({ id: "ST-40", title: "补齐错误码枚举定义", state: { kind: "closed", outcome: "finished", by: "owner" }, bot_id: "dev", created: now - 7200_000, updated: now - 3600_000, goals: 1, detail_stamp: 1 })],
    ["ST-42", itemView({ id: "ST-42", title: "重构导出任务的异步队列与重试退避", state: { kind: "active" }, bot_id: "dev", deps: ["ST-40"], source: "script", parent: { item: "ST-WF" }, created: now - 3600_000, updated: now, goals: 2, detail_stamp: 2, has_branch: true })],
    ["ST-45", itemView({ id: "ST-45", title: "切换前端导出监控大盘数据源", state: { kind: "active" }, waits: ["prerequisite"], deps: ["ST-42"], bot_id: "qa", created: now - 1800_000, updated: now, goals: 1, detail_stamp: 1 })],
    ["ST-WF", itemView({ id: "ST-WF", title: "并行编排导出模块改造与独立终审", state: { kind: "active" }, waits: ["workflow"], bot_id: "steve", created: now - 1800_000, updated: now, goals: 1, detail_stamp: 1, has_branch: true })],
    ["ST-PERM", itemView({ id: "ST-PERM", title: "推送 PR #719 变基分支并核对权限状态", state: { kind: "active" }, waits: ["decision"], bot_id: "dev", created: now - 1600_000, updated: now - 10_000, goals: 1, detail_stamp: 1, has_branch: true })],
    ["ST-WF-REJECTED", itemView({ id: "ST-WF-REJECTED", title: "复核未通过待调整", state: { kind: "active" }, bot_id: "steve", created: now - 3600_000, updated: now - 60_000, goals: 1, detail_stamp: 1 })],
    ["ST-WF-DONE", itemView({ id: "ST-WF-DONE", title: "已完成：并行调研与独立终审收口", state: { kind: "closed", outcome: "finished", by: "owner" }, bot_id: "steve", created: now - 5400_000, updated: now - 300_000, goals: 1, detail_stamp: 1 })],
    ["ST-DEC", itemView({ id: "ST-DEC", title: "确认数据库迁移停机窗口", state: { kind: "active" }, waits: ["decision"], bot_id: "dev", created: now - 1500_000, updated: now, goals: 1, detail_stamp: 1 })],
    ["ST-CLEAN", itemView({ id: "ST-CLEAN", title: "干净分支无差异验证", state: { kind: "active" }, bot_id: "dev", created: now - 1400_000, updated: now, goals: 1, detail_stamp: 1, has_branch: true })],
    ["ST-GITERR", itemView({ id: "ST-GITERR", title: "Git 查询异常提示验证", state: { kind: "active" }, bot_id: "dev", created: now - 1300_000, updated: now, goals: 1, detail_stamp: 1, has_branch: true })],
    ["ST-LARGE", itemView({ id: "ST-LARGE", title: "大分支截断与按需加载 diff 验证", state: { kind: "active" }, bot_id: "dev", created: now - 1250_000, updated: now, goals: 1, detail_stamp: 1, has_branch: true })],
    ["ST-MERGED", itemView({ id: "ST-MERGED", title: "已合并分支状态显示验证", state: { kind: "active" }, bot_id: "dev", created: now - 1200_000, updated: now, goals: 1, detail_stamp: 1, has_branch: true })],
    ["ST-UNAVAIL", itemView({ id: "ST-UNAVAIL", title: "Git 节点不可用重试恢复验证", state: { kind: "active" }, bot_id: "dev", created: now - 1150_000, updated: now, goals: 1, detail_stamp: 1, has_branch: true })],
    ["ST-OUTDATED", itemView({ id: "ST-OUTDATED", title: "Node 版本过旧提示与重试升级验证", state: { kind: "active" }, bot_id: "dev", created: now - 1125_000, updated: now, goals: 1, detail_stamp: 1, has_branch: true })],
    ["ST-FALLBACK", itemView({ id: "ST-FALLBACK", title: "节点离线会话回退列表与补丁打开验证", state: { kind: "active" }, bot_id: "dev", created: now - 1100_000, updated: now, goals: 1, detail_stamp: 1, has_branch: true })],
    ["ST-DONE", itemView({ id: "ST-DONE", title: "已完成：补齐异步队列监控指标", state: { kind: "closed", outcome: "finished", by: "owner" }, bot_id: "dev", created: now - 7200_000, updated: now - 600_000, goals: 1, detail_stamp: 1 })],
    ["ST-FAIL", itemView({ id: "ST-FAIL", title: "失败结束：压测环境连接超时", state: { kind: "closed", outcome: "failed", by: "rule" }, bot_id: "dev", created: now - 7200_000, updated: now - 500_000, goals: 1, detail_stamp: 1 })],
    ["ST-DROP", itemView({ id: "ST-DROP", title: "已放弃：旧版轮询兼容方案", state: { kind: "closed", outcome: "cancelled", by: "owner" }, bot_id: "dev", created: now - 7200_000, updated: now - 400_000, goals: 1, detail_stamp: 1 })],
    ["ST-ARCH", itemView({ id: "ST-ARCH", title: "已归档：第一期脚本原型", state: { kind: "closed", outcome: "finished", by: "owner" }, archived: true, bot_id: "dev", created: now - 9600_000, updated: now - 300_000, goals: 1, detail_stamp: 1 })],
  ])

  const sessions = [
    sessionView({ id: "ses_1", ws: "default", item_id: "ST-42", no: 1, bot_id: "dev", title: "拆分异步队列契约与初版重试", harness: "claude-code", model: "claude-opus-4-6", device_id: "hub", node_id: "local", status: "ended", readonly: false, cwd: "/workspace/acme-export", source: "Steve", created: now - 3000_000, updated: now - 2990_000 }),
    sessionView({ id: "ses_2", ws: "default", item_id: "ST-42", no: 2, bot_id: "dev", title: "补齐超时结构化日志并跑回归测试", harness: "claude-code", model: "claude-opus-4-6", device_id: "hub", node_id: "local", status: "running", readonly: false, cwd: "/workspace/acme-export", source: "Steve", created: now - 900_000, updated: now }),
    sessionView({ id: "ses_wf", ws: "default", item_id: "ST-WF", no: 1, bot_id: "steve", title: "提交工作流并等待子任务", harness: "claude-code", model: "claude-opus-4-6", device_id: "hub", node_id: "local", status: "idle", readonly: false, cwd: "/workspace/acme-export", source: "Steve", created: now - 1800_000, updated: now - 600_000 }),
    sessionView({ id: "ses_perm", ws: "default", item_id: "ST-PERM", no: 1, bot_id: "dev", title: "推送 steve/st-263 分支", harness: "claude-code", model: "claude-opus-4-6", device_id: "hub", node_id: "local", status: "running", busy: true, readonly: false, cwd: "/workspace/acme-export", source: "Steve", created: now - 300_000, updated: now }),
    sessionView({ id: "ses_fb", ws: "default", item_id: "ST-FALLBACK", no: 1, bot_id: "dev", title: "离线回退编辑记录会话", harness: "claude-code", model: "claude-opus-4-6", device_id: "hub", node_id: "local", status: "ended", readonly: false, cwd: "/workspace/acme-export", source: "Steve", created: now - 900_000, updated: now }),
  ]

  // 60+ non-folding timeline rows on ST-42 to verify VirtualList windowing (> 40 threshold) & scroll restore
  const longTimeline = [
    { id: 1, ts: now - 3500_000, actor: "steve", kind: "sys", text: "建立事项并派发给开发 Bot", session_id: null },
    { id: 2, ts: now - 3000_000, actor: "steve", kind: "session", text: "开始会话 #1", session_id: "ses_1" },
  ]
  for (let n = 0; n < 56; n++) {
    longTimeline.push({
      id: 10 + n,
      ts: now - (2500 - n * 30) * 1000,
      actor: "me",
      kind: "me",
      text: `第 ${n + 1} 条补充确认：保持幂等键与重试上限一致。`,
      session_id: n > 28 ? "ses_2" : "ses_1",
    })
  }
  longTimeline.push({ id: 90, ts: now - 60_000, actor: "dev", kind: "sess", text: "ses_2", session_id: "ses_2" })

  const gitReady = {
    status: "ready",
    branch: "feat/export-async-queue",
    base: "origin/main",
    worktree: "/workspace/acme-export",
    head: "a1b2c3d4e5f67890",
    dirty: true,
    dirty_files: 1,
    merged: false,
    truncated: false,
    commits: [
      { hash: "a1b2c3d4e5f67890", abbrev: "a1b2c3d", subject: "fix(queue): guard reentrant cancel retry counter", body: null, author: "dev", at: now - 180_000 },
      { hash: "9876543210fedcba", abbrev: "9876543", subject: "feat(queue): add bounded exponential backoff worker", body: null, author: "dev", at: now - 900_000 },
    ],
    total_commits: 2,
    omitted_commits: 0,
    files: [
      {
        path: "src/worker.rs",
        status: "modified",
        added: 18,
        removed: 4,
        binary: false,
      },
      {
        path: "src/queue_test.rs",
        status: "added",
        added: 42,
        removed: 0,
        binary: false,
      },
    ],
    total_files: 2,
    omitted_files: 0,
    total_added: 60,
    total_removed: 4,
  }

  const gitFileDiffs = new Map([
    [
      "ST-42:src/worker.rs",
      {
        status: "ready",
        path: "src/worker.rs",
        change: "modified",
        added: 18,
        removed: 4,
        binary: false,
        patch: "@@ -10,4 +10,7 @@\n-let delay = 500;\n+const MAX_RETRY_MS: u64 = 30_000;\n+let delay = compute_backoff(attempt, MAX_RETRY_MS);\n emit_retry_metric(attempt, delay);",
        truncated: false,
      },
    ],
    [
      "ST-42:src/queue_test.rs",
      {
        status: "ready",
        path: "src/queue_test.rs",
        change: "added",
        added: 42,
        removed: 0,
        binary: false,
        patch: "@@ -0,0 +1,3 @@\n+#[test]\n+fn retries_stop_on_cancel() {}\n",
        truncated: false,
      },
    ],
    [
      "ST-LARGE:src/oversized.rs",
      {
        status: "ready",
        path: "src/oversized.rs",
        change: "modified",
        added: 9500,
        removed: 120,
        binary: false,
        patch: "@@ -1,2 +1,4 @@\n-old_generated_table();\n+new_generated_table();\n+// ... truncated huge hunk ...",
        truncated: true,
      },
    ],
  ])

  const wfActive = {
    run: {
      id: "wf_run_1",
      parent_item_id: "ST-WF",
      parent_cycle: 1,
      goal_version: 1,
      status: "running",
      active_script_version: 2,
      run_revision: 4,
      single_session_override: false,
      cycle_attempts_used: 3,
      cycle_attempts_limit: 8,
      script_versions_used: 2,
      script_versions_limit: 4,
      review_gate: { status: "blocked", reason: { code: "missing_review" } },
      created_at: now - 600_000,
      updated_at: now,
      calls: [
        { id: "c_impl", phase: "build", title: "实现异步队列与重试退避", prompt_preview: "实现有界退避与结构化日志", occurrence: 1, is_review: false, status: "completed", result_preview: "已补齐有界退避 worker 与单元测试", created_at: now - 600_000, updated_at: now - 300_000 },
        { id: "c_test", phase: "verify", title: "边界压力测试", prompt_preview: "验证 1000 并发导出取消语义", occurrence: 1, is_review: false, status: "dispatched", created_at: now - 300_000, updated_at: now },
        { id: "c_wait", phase: "gate", title: "等待审批迁移方案", prompt_preview: "等待主人确认数据库迁移方案", occurrence: 1, is_review: false, status: "dispatched", created_at: now - 150_000, updated_at: now },
        { id: "c_rev", phase: "review", title: "独立终审门禁", prompt_preview: "由复核 Bot 独立审查 diff", occurrence: 1, is_review: true, status: "queued", created_at: now - 100_000, updated_at: now },
      ],
      attempts: [
        { id: "att_1", call_id: "c_impl", attempt_no: 1, child_item_id: "ST-42", child_title: "重构导出任务的异步队列与重试退避", child_sessions: [], bot_id: "dev", harness: "claude-code", model: "claude-opus-4-6", status: "succeeded", created_at: now - 600_000, settled_at: now - 300_000 },
        { id: "att_2", call_id: "c_test", attempt_no: 1, child_item_id: "ST-45", child_sessions: [], bot_id: "qa", harness: "codex", model: "gpt-5.4", status: "failed", error_code: "timeout", error_message: "首次压测超时，调整连接池重试", created_at: now - 280_000, settled_at: now - 180_000 },
        { id: "att_3", call_id: "c_test", attempt_no: 2, child_item_id: "ST-45", child_title: "切换前端导出监控大盘数据源", child_progress: "正在压测 1000 并发取消语义", child_plan_done: 2, child_plan_total: 3, child_sessions: [
          {
            session_id: "ses_child_wf",
            title: "压测子项会话",
            status: "running",
            harness: "codex",
            subtasks: [
              { id: "sub_wf_child_1", origin: "subagent", status: "running", title: "压测子代理：检查连接池", actor: "qa", can_cancel: false, usage: { input: 2400, output: 600, reasoning: 120, cost: { decimal: "0.015", currency: "USD" } } },
              { id: "sub_wf_child_2", origin: "background_task", status: "done", title: "预热测试夹具", can_cancel: false },
            ],
          },
        ], bot_id: "qa", harness: "codex", model: "gpt-5.4", status: "dispatched", created_at: now - 170_000 },
        { id: "att_4", call_id: "c_wait", attempt_no: 1, child_item_id: "ST-DEC", child_title: "确认数据库迁移停机窗口", child_sessions: [], bot_id: "dev", harness: "claude-code", model: "claude-opus-4-6", status: "blocked", created_at: now - 140_000 },
      ],
    },
  }

  const wfCompleted = {
    run: {
      id: "wf_run_done",
      parent_item_id: "ST-WF-DONE",
      parent_cycle: 1,
      goal_version: 1,
      status: "completed",
      active_script_version: 1,
      run_revision: 3,
      single_session_override: false,
      review_verified_call_id: "c_done_rev",
      cycle_attempts_used: 2,
      cycle_attempts_limit: 8,
      script_versions_used: 1,
      script_versions_limit: 4,
      review_gate: { status: "verified", review_call_id: "c_done_rev" },
      result_preview: "队列与监控双模块均通过独立复核",
      created_at: now - 4800_000,
      updated_at: now - 300_000,
      calls: [
        { id: "c_done_1", phase: "work", title: "后端实现与单测", prompt_preview: "实现异步队列核心逻辑", occurrence: 1, is_review: false, status: "completed", result_preview: "队列核心逻辑与单测通过", created_at: now - 4800_000, updated_at: now - 1800_000 },
        { id: "c_done_rev", phase: "review", title: "独立终审", prompt_preview: "核对改动与验证", occurrence: 1, is_review: true, status: "completed", result_preview: "边界检查完备，允许合入", review_approved: true, created_at: now - 1700_000, updated_at: now - 300_000 },
      ],
      attempts: [
        { id: "att_d1", call_id: "c_done_1", attempt_no: 1, child_item_id: "ST-42", child_title: "后端实现与单测", child_sessions: [], bot_id: "dev", harness: "claude-code", model: "claude-opus-4-6", status: "succeeded", created_at: now - 4800_000, settled_at: now - 1800_000 },
        { id: "att_d2", call_id: "c_done_rev", attempt_no: 1, child_item_id: "ST-40", child_title: "独立终审", child_sessions: [], bot_id: "qa", harness: "codex", model: "gpt-5.4", status: "succeeded", created_at: now - 1700_000, settled_at: now - 300_000 },
      ],
    },
  }

  const decisions = [
    decisionView({
      id: "dec_1",
      item_id: "ST-DEC",
      kind: "ask",
      subject_type: "item",
      subject_id: "ST-DEC",
      question: { kind: "raw", text: "是否允许今晚 23:00 执行 2 分钟只读切换？" },
      options: ["允许", "延期到明早"],
      requested_by: "dev",
      created: now - 120_000,
    }),
    decisionView({
      id: "dec_perm",
      item_id: "ST-PERM",
      session_id: "ses_perm",
      kind: "approve",
      subject_type: "tool_call",
      subject_id: "tool_perm_push",
      question: { kind: "raw", text: "允许执行：git push origin steve/st-263 --token tok_demo_263" },
      draft: JSON.stringify({ command: "git push origin steve/st-263 --token tok_demo_263" }),
      options: ["allow_once|允许这一次|allow_once", "allow_always|始终允许|allow_always"],
      requested_by: "dev",
      created: now - 20_000,
    }),
  ]

  const wfRejected = {
    run: {
      id: "wf_run_rej",
      parent_item_id: "ST-WF-REJECTED",
      parent_cycle: 1,
      goal_version: 1,
      status: "paused",
      pause_reason: "review_gate_blocked",
      active_script_version: 1,
      run_revision: 2,
      single_session_override: false,
      cycle_attempts_used: 2,
      cycle_attempts_limit: 8,
      script_versions_used: 1,
      script_versions_limit: 4,
      review_gate: { status: "blocked", reason: { code: "not_approved" } },
      created_at: now - 3600_000,
      updated_at: now - 60_000,
      calls: [
        { id: "c_rej_w", phase: "work", title: "限流策略实现", prompt_preview: "实现令牌桶限流", occurrence: 1, is_review: false, status: "completed", result_preview: "核心逻辑已提交", created_at: now - 3600_000, updated_at: now - 1800_000 },
        { id: "c_rej_r", phase: "review", title: "独立终审", prompt_preview: "复核限流实现", occurrence: 1, is_review: true, status: "completed", result_preview: "发现 2 处阻断问题：未校验空队列边界", review_approved: false, created_at: now - 1700_000, updated_at: now - 60_000 },
      ],
      attempts: [
        { id: "att_r1", call_id: "c_rej_w", attempt_no: 1, child_item_id: "ST-42", child_sessions: [], bot_id: "dev", harness: "claude-code", model: "claude-opus-4-6", status: "succeeded", created_at: now - 3600_000, settled_at: now - 1800_000 },
        { id: "att_r2", call_id: "c_rej_r", attempt_no: 1, child_item_id: "ST-40", child_sessions: [], bot_id: "qa", harness: "codex", model: "gpt-5.4", status: "succeeded", created_at: now - 1700_000, settled_at: now - 60_000 },
      ],
    },
  }

  return {
    rev: 1,
    items,
    sessions,
    decisions,
    longTimeline,
    gitReady,
    gitFileDiffs,
    wfActive,
    wfRejected,
    wfCompleted,
    wfRequests: 0,
    gitRequests: [],
    gitRefreshRequests: [],
    gitDiffRequests: [],
    unavailRecovered: false,
    outdatedRecovered: false,
    permResolved: false,
    wfHold: null,
  }
}

async function mountRoute(page, state, calls, theme = "light", { mockSse = false } = {}) {
  await page.addInitScript(({ t, enableSse }) => {
    localStorage.setItem("steve-lang", "zh-CN")
    localStorage.setItem("steve-onboarded", "1")
    localStorage.setItem("steve-theme", t)
    if (enableSse) {
      const sources = []
      window.__mockSseSources = sources
      window.__emitSse = (payload) => {
        const data = JSON.stringify(payload)
        for (const s of sources) s.onmessage?.({ data, lastEventId: "" })
      }
      window.EventSource = class MockEventSource {
        constructor(url) {
          this.url = url
          this.readyState = 1
          this.onopen = null
          this.onmessage = null
          this.onerror = null
          sources.push(this)
          queueMicrotask(() => this.onopen?.(new Event("open")))
        }
        addEventListener() {}
        removeEventListener() {}
        close() { this.readyState = 2 }
      }
    }
  }, { t: theme, enableSse: mockSse })

  await page.route("**/*", async (route) => {
    const req = route.request(), u = new URL(req.url()), p = u.pathname
    if (u.origin !== base) return route.abort()
    if (p === "/auth/hello") return route.fulfill({ json: { name: "steve", version: "0.14.1", api: 2, login: { token: false, oidc: false } } })
    if (!p.startsWith("/api/")) return route.continue()
    if (p === "/api/shell") return route.fulfill({ json: { version: "0.14.1", web_version: "0.14.1", owner: state.owner ?? true, workspace: ws, workspaces: [ws], bots, allBots: bots.map((b) => ({ id: b.id, name: b.name, workspaces: b.workspaces })), projects: [], tags: [], tagUses: {}, settings: { onboard: "1" }, devices, runtimes } })
    if (p === "/api/snapshot") return route.fulfill({ json: snapshotViews({ item: [...state.items.values()], session: state.sessions, decision: state.decisions }, { rev: state.rev }) })
    if (p === "/api/views") {
      const kind = u.searchParams.get("kind")
      const idsParam = u.searchParams.get("ids")
      const wanted = idsParam ? new Set(idsParam.split(",")) : null
      const baseList = kind === "item" ? [...state.items.values()] : kind === "session" ? state.sessions : kind === "decision" ? state.decisions : []
      const list = wanted ? baseList.filter((x) => wanted.has(x.id)) : baseList
      return route.fulfill({ json: viewsResponse(list, state.rev) })
    }
    if (p === "/api/items/bulk" && req.method() === "POST") {
      const body = req.postDataJSON()
      calls.push({ kind: "bulk", body })
      state.rev += 1
      return route.fulfill({ json: { ok: true, n: body.ids?.length ?? 0 }, headers: { "x-steve-rev": String(state.rev) } })
    }
    if (p === "/api/summary") return route.fulfill({ json: { ws: "default", workspace_name: ws.name, thinking: false, hold: null } })
    if (p === "/api/devices") return route.fulfill({ json: { devices } })
    if (p === "/api/runtimes") return route.fulfill({ json: runtimes })
    if (p === "/api/nodes") return route.fulfill({ json: { nodes: [] } })
    if (p === "/api/node-harnesses") return route.fulfill({ json: { nodes: {} } })
    if (p === "/api/vitals") return route.fulfill({ json: { nodes: {} } })
    if (p === "/api/node-tags") return route.fulfill({ json: { tags: {} } })
    if (p === "/api/bot-teams") return route.fulfill({ json: { default: null, editable: true, teams: [] } })
    if (p === "/api/stream") return route.abort("blockedbyclient")
    if (p === "/api/kb/uses") return route.fulfill({ json: { hits: [] } })

    const decMatch = /^\/api\/decisions\/([^/]+)$/.exec(p)
    if (decMatch && req.method() === "POST") {
      const decId = decodeURIComponent(decMatch[1])
      const body = req.postDataJSON()
      calls.push({ kind: "decision", id: decId, body })
      state.permResolved = true
      state.decisions = state.decisions.filter((d) => d.id !== decId)
      const permItem = state.items.get("ST-PERM")
      if (permItem) state.items.set("ST-PERM", { ...permItem, waits: [], revision: permItem.revision + 1, updated: Date.now() })
      state.rev += 1
      return route.fulfill({ json: { ok: true }, headers: { "x-steve-rev": String(state.rev) } })
    }

    const actionMatch = /^\/api\/items\/([^/]+)\/actions$/.exec(p)
    if (actionMatch && req.method() === "POST") {
      const id = decodeURIComponent(actionMatch[1])
      const body = req.postDataJSON()
      calls.push({ kind: "action", id, body })
      const cur = state.items.get(id)
      if (cur) {
        const nextState = body.action === "pause"
          ? { kind: "paused" }
          : body.action === "resume"
            ? { kind: "active" }
            : body.action === "drop"
              ? { kind: "closed", outcome: "cancelled", by: "owner" }
              : cur.state
        state.items.set(id, { ...cur, state: nextState, revision: cur.revision + 1, updated: Date.now() })
      }
      state.rev += 1
      return route.fulfill({ json: { ok: true }, headers: { "x-steve-rev": String(state.rev) } })
    }

    const lifeMatch = /^\/api\/items\/([^/]+)\/lifecycle$/.exec(p)
    if (lifeMatch && req.method() === "POST") {
      const id = decodeURIComponent(lifeMatch[1])
      const body = req.postDataJSON()
      calls.push({ kind: "lifecycle", id, body })
      const cur = state.items.get(id)
      if (cur) {
        const nextState = body.command === "finish"
          ? { kind: "closed", outcome: "finished", by: "owner" }
          : body.command === "new_cycle"
            ? { kind: "active" }
            : cur.state
        state.items.set(id, {
          ...cur,
          state: nextState,
          cycle: body.command === "new_cycle" ? cur.cycle + 1 : cur.cycle,
          revision: cur.revision + 1,
          updated: Date.now(),
        })
      }
      state.rev += 1
      return route.fulfill({ json: { ok: true }, headers: { "x-steve-rev": String(state.rev) } })
    }

    const itemHandoffMatch = /^\/api\/items\/([^/]+)\/handoff$/.exec(p)
    const sessionHandoffMatch = /^\/api\/sessions\/([^/]+)\/handoff$/.exec(p)
    if ((itemHandoffMatch || sessionHandoffMatch) && req.method() === "POST") {
      const targetId = decodeURIComponent((itemHandoffMatch ?? sessionHandoffMatch)[1])
      const kind = itemHandoffMatch ? "handoff" : "session_handoff"
      const body = req.postDataJSON()
      calls.push({ kind, id: targetId, body })
      const parentItemId = itemHandoffMatch
        ? targetId
        : (state.sessions.find((s) => s.id === targetId)?.item_id ?? "ST-42")
      const nextId = `ses_handoff_${calls.length}`
      const nextBot = body.bot ?? state.items.get(parentItemId)?.bot_id ?? "steve"
      const nextHarness = body.harness ?? bots.find((b) => b.id === nextBot)?.harness ?? "claude-code"
      state.sessions.push(
        sessionView({
          id: nextId,
          ws: "default",
          item_id: parentItemId,
          no: state.sessions.filter((s) => s.item_id === parentItemId).length + 1,
          bot_id: nextBot,
          title: "交接新会话",
          harness: nextHarness,
          model: body.model ?? null,
          device_id: "hub",
          node_id: "local",
          status: "running",
          readonly: false,
          cwd: "/workspace/acme-export",
          source: "Steve",
          created: Date.now(),
          updated: Date.now(),
        }),
      )
      state.rev += 1
      return route.fulfill({ json: { session: nextId }, headers: { "x-steve-rev": String(state.rev) } })
    }

    const wfMatch = /^\/api\/items\/([^/]+)\/workflow$/.exec(p)
    if (wfMatch) {
      const id = decodeURIComponent(wfMatch[1])
      if (id === "ST-WF") {
        state.wfRequests += 1
        if (state.wfHold) await state.wfHold
      }
      return route.fulfill({
        json: id === "ST-WF" ? state.wfActive : id === "ST-WF-REJECTED" ? state.wfRejected : id === "ST-WF-DONE" ? state.wfCompleted : { run: null },
      })
    }

    const gitDiffMatch = /^\/api\/items\/([^/]+)\/git\/diff$/.exec(p)
    if (gitDiffMatch) {
      const id = decodeURIComponent(gitDiffMatch[1])
      const pathParam = u.searchParams.get("path") ?? ""
      state.gitDiffRequests.push({ id, path: pathParam })
      const hit = state.gitFileDiffs.get(`${id}:${pathParam}`)
      if (hit) return route.fulfill({ json: hit })
      return route.fulfill({
        json: { status: "not_found", path: pathParam, added: 0, removed: 0, binary: false, patch: "", truncated: false },
      })
    }

    const gitMatch = /^\/api\/items\/([^/]+)\/git$/.exec(p)
    if (gitMatch) {
      const id = decodeURIComponent(gitMatch[1])
      const refresh = u.searchParams.get("refresh") === "1"
      state.gitRequests.push(id)
      if (refresh) state.gitRefreshRequests.push(id)
      if (id === "ST-GITERR") {
        return route.fulfill({ status: 500, json: { error: "node rpc timeout" } })
      }
      if (id === "ST-CLEAN") {
        return route.fulfill({ json: { status: "ready", branch: "feat/clean-branch", base: "trunk", worktree: "/workspace/acme-export", head: "abcdef1234", dirty: false, dirty_files: 0, merged: false, commits: [], total_commits: 0, omitted_commits: 0, files: [], total_files: 0, omitted_files: 0, total_added: 0, total_removed: 0, truncated: false } })
      }
      if (id === "ST-MERGED") {
        return route.fulfill({ json: { status: "ready", branch: "feat/already-merged", base: "origin/main", worktree: "/workspace/acme-export", head: "deadbeef", dirty: false, dirty_files: 0, merged: true, commits: [], total_commits: 0, omitted_commits: 0, files: [], total_files: 0, omitted_files: 0, total_added: 0, total_removed: 0, truncated: false } })
      }
      if (id === "ST-LARGE") {
        return route.fulfill({
          json: {
            status: "ready",
            branch: "feat/huge-branch",
            base: "origin/main",
            worktree: "/workspace/acme-export",
            head: "beadfeed",
            dirty: false,
            dirty_files: 0,
            merged: false,
            commits: state.gitReady.commits,
            total_commits: 206,
            omitted_commits: 204,
            files: [{ path: "src/oversized.rs", status: "modified", added: 9500, removed: 120, binary: false }],
            total_files: 528,
            omitted_files: 527,
            total_added: 9600,
            total_removed: 120,
            truncated: true,
          },
        })
      }
      if (id === "ST-UNAVAIL") {
        if (refresh || state.unavailRecovered) {
          state.unavailRecovered = true
          return route.fulfill({ json: { ...state.gitReady, branch: "feat/recovered" } })
        }
        return route.fulfill({
          json: {
            status: "unavailable",
            reason: "git output exceeded MAX_FRAME",
            branch: "feat/recovered",
            base: null,
            worktree: "/workspace/acme-export",
            head: null,
            dirty: false,
            dirty_files: 0,
            merged: false,
            commits: [],
            total_commits: 0,
            omitted_commits: 0,
            files: [],
            total_files: 0,
            omitted_files: 0,
            total_added: 0,
            total_removed: 0,
            truncated: false,
          },
        })
      }
      if (id === "ST-OUTDATED") {
        if (refresh || state.outdatedRecovered) {
          state.outdatedRecovered = true
          return route.fulfill({ json: { ...state.gitReady, branch: "feat/outdated-node" } })
        }
        return route.fulfill({
          json: {
            status: "node_outdated",
            reason: "Connected node version is too old for bounded Git inspection; please upgrade the node.",
            branch: "feat/outdated-node",
            base: null,
            worktree: "/workspace/acme-export",
            head: null,
            dirty: false,
            dirty_files: 0,
            merged: false,
            commits: [],
            total_commits: 0,
            omitted_commits: 0,
            files: [],
            total_files: 0,
            omitted_files: 0,
            total_added: 0,
            total_removed: 0,
            truncated: false,
          },
        })
      }
      if (id === "ST-FALLBACK") {
        return route.fulfill({
          json: {
            status: "offline",
            reason: "execution node offline",
            branch: "feat/offline-fallback",
            base: null,
            worktree: "/workspace/acme-export",
            head: null,
            dirty: false,
            dirty_files: 0,
            merged: false,
            commits: [],
            total_commits: 0,
            omitted_commits: 0,
            files: [],
            total_files: 0,
            omitted_files: 0,
            total_added: 0,
            total_removed: 0,
            truncated: false,
          },
        })
      }
      return route.fulfill({
        json: id === "ST-42" || id === "ST-WF"
          ? state.gitReady
          : { status: "no_workspace", branch: null, base: null, worktree: null, head: null, dirty: false, dirty_files: 0, merged: false, commits: [], total_commits: 0, omitted_commits: 0, files: [], total_files: 0, omitted_files: 0, total_added: 0, total_removed: 0, truncated: false },
      })
    }

    const itemMatch = /^\/api\/items\/([^/]+)$/.exec(p)
    if (itemMatch) {
      const id = decodeURIComponent(itemMatch[1])
      const v = state.items.get(id)
      if (v) {
        return route.fulfill({
          json: {
            id,
            source: v.source === "script" ? ["workflow", "script"] : ["对话", "chat"],
            cwd: "/workspace/acme-export",
            branch:
              id === "ST-42" || id === "ST-WF"
                ? "feat/export-async-queue"
                : id === "ST-CLEAN"
                  ? "feat/clean-branch"
                  : id === "ST-LARGE"
                    ? "feat/huge-branch"
                    : id === "ST-MERGED"
                      ? "feat/already-merged"
                      : id === "ST-UNAVAIL"
                        ? "feat/recovered"
                        : id === "ST-OUTDATED"
                          ? "feat/outdated-node"
                          : id === "ST-FALLBACK"
                            ? "feat/offline-fallback"
                            : null,
            plan: id === "ST-42"
              ? [
                  { step: "拆出有界异步队列与重试退避常量", done: true },
                  { step: "修复取消重入计数并补结构化日志", done: true },
                  { step: "跑完边界并发回归与性能核对", done: false },
                ]
              : [],
            goalsList: [{ version: 1, text: v.title, created: now - 3600_000 }],
            planRounds: [],
            timeline:
              id === "ST-42" || id === "ST-WF"
                ? state.longTimeline
                : id === "ST-FALLBACK"
                  ? [{ id: 1, ts: now - 600_000, actor: "dev", kind: "sess", text: "ses_fb", session_id: "ses_fb" }]
                  : [{ id: 1, ts: now - 600_000, actor: "steve", kind: "sys", text: "建立事项", session_id: null }],
            artifacts: id === "ST-42"
              ? [{ id: "art_report", kind: "报告", title: "导出队列压测摘要.md", location: "docs/export-bench.md", created: now - 120_000, delivery_id: null }]
              : [],
            sessionSubtasks: id === "ST-42"
              ? {
                  ses_1: [
                    { id: "sub_s1_old", origin: "subagent", status: "done", title: "早期结构梳理", actor: "explorer", can_cancel: false, duration_ms: 820, usage: { input: 1500, output: 300, cost: { decimal: "0.02", currency: "USD" } } },
                    { id: "sub_s1_d2", origin: "background_task", status: "done", title: "基线单测执行", can_cancel: false, duration_ms: 410 },
                    { id: "sub_s1_d3", origin: "subagent", status: "done", title: "接口契约核对", can_cancel: false, duration_ms: 520 },
                    { id: "sub_s1_d4", origin: "background_task", status: "done", title: "依赖清理检查", can_cancel: false, duration_ms: 210 },
                    { id: "sub_s1_fail", origin: "subagent", status: "failed", title: "超时竞态复现", error: "连接池锁超时", can_cancel: false, duration_ms: 930 },
                  ],
                }
              : {},
            decisions: [],
            dependents: id === "ST-42" ? ["ST-45"] : [],
            annotations: [],
          },
        })
      }
    }

    if (p.startsWith("/api/sessions/ses_fb/events")) {
      return route.fulfill({
        json: {
          events: [
            { seq: 1, kind: "user", ts: now - 600_000, data: { text: "修复离线回退文件的超时参数。", via: "me" } },
            {
              seq: 2,
              kind: "tool",
              ts: now - 500_000,
              data: {
                tool: {
                  id: "tool_fb",
                  name: "edit_file",
                  category: "edit",
                  target: "src/fallback.rs",
                  phase: "succeeded",
                  result: [{ type: "diff", path: "src/fallback.rs", old: "let old_timeout = 100;", new: "const MAX_TIMEOUT_MS: u64 = 500;", added: 1, removed: 1 }],
                },
              },
            },
            { seq: 3, kind: "text", ts: now - 400_000, data: { role: "answer", text: "已更新 `src/fallback.rs`。" } },
          ],
          next: null,
        },
      })
    }
    if (p.startsWith("/api/sessions/ses_wf/events")) {
      return route.fulfill({
        json: {
          events: [
            { seq: 1, kind: "user", ts: now - 1200_000, data: { text: "拆分工作流子任务", via: "me" } },
            { seq: 2, kind: "tool", ts: now - 900_000, data: { tool: { id: "tool_wf", origin: "steve", name: "mcp__steve__steve_workflow_run", category: "steve", phase: "succeeded", action: { type: "tool", args: { action: "submit" } } } } },
            { seq: 3, kind: "turn_end", ts: now - 600_000, data: { stopReason: "end_turn" } },
          ],
          next: null,
        },
      })
    }
    if (p.startsWith("/api/sessions/ses_perm/events")) {
      const verbatimPostCmd = 'curl -H "Authorization: Bearer tok_post_99" "https://api.example.com/status?token=url_tok_99"'
      const permCmd = "git push origin steve/st-263 --token tok_demo_263"
      const evs = [
        { seq: 1, kind: "user", ts: now - 120_000, data: { text: "推送变基分支", via: "me" } },
        { seq: 2, kind: "tool", ts: now - 30_000, data: { tool: { id: "tool_perm_push", origin: "harness", name: "Bash", category: "exec", title: verbatimPostCmd, target: verbatimPostCmd, phase: "running", action: { type: "exec", command: verbatimPostCmd } } } },
      ]
      if (!state.permResolved) evs.push({ seq: 3, kind: "permission", ts: now - 20_000, data: { decision: "dec_perm", title: permCmd } })
      return route.fulfill({ json: { events: evs, next: null } })
    }
    if (p.startsWith("/api/sessions/") && p.endsWith("/events")) {
      return route.fulfill({
        json: {
          events: [
            { seq: 1, kind: "user", ts: now - 600_000, data: { text: "按复核意见补齐超时结构化日志，并修复重入取消时的重试计数。", via: "me" } },
            { seq: 2, kind: "text", ts: now - 400_000, data: { role: "thought", text: "检查队列重试取消后的状态复位。" } },
            {
              seq: 3,
              kind: "tool",
              ts: now - 30_000,
              data: {
                tool: {
                  id: "tool_live_cargo",
                  origin: "harness",
                  name: "Bash",
                  category: "exec",
                  title: "cargo test --package export_worker -- --nocapture",
                  target: "cargo test --package export_worker -- --nocapture",
                  phase: "running",
                  action: { type: "exec", command: "cargo test --package export_worker -- --nocapture" },
                },
              },
            },
          ],
          next: null,
        },
      })
    }
    if (p.startsWith("/api/sessions/") && p.endsWith("/queued")) return route.fulfill({ json: [] })
    if (p.startsWith("/api/permission-policy/sessions/")) return route.fulfill({ json: { policy: "auto", status: "applied", target: "auto", applied: "auto", desired: null, native_id: null, refused: null, unknown: false, released: false } })
    if (p.startsWith("/api/stats/items/")) {
      return route.fulfill({
        json: {
          usage: { total: 428000, input: 18000, output: 4200, cache_read: 405800, cache_create: 0, est: 0.34, reported: 0.34, hit_rate: 0.94, coverage: { state: "complete", total: 1, known: 1 } },
          facts: { agent_ms: 480_000, wait_ms: 120_000, done_at: null },
          age_ms: 3600_000,
        },
      })
    }
    if (p.startsWith("/api/stats/")) return route.fulfill({ status: 404, json: {} })
    return route.fulfill({ status: 404, json: {} })
  })
}

const noOverflow = async (page, label) => {
  const ok = await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth + 1)
  assert.equal(ok, true, `${label}: horizontal overflow detected`)
}

const errors = []
try {
  /* ── 1. Desktop 1440px Light: Calm Rail, Muse Poke, Confirmations (Cancel/Escape/Confirm), Git Tab, Virtualized Round-Trip, Single-Mascot Session ── */
  {
    const state = buildState(), calls = []
    const page = await browser.newPage({ locale: "zh-CN", viewport: { width: 1440, height: 900 }, reducedMotion: "reduce" })
    page.setDefaultTimeout(10000)
    page.on("pageerror", (e) => { console.error("pageerror:", e); errors.push(`desktop-light: ${e.message}`) })
    await mountRoute(page, state, calls, "light")

    await page.goto(`${base}/#/items/ST-42`)
    await page.locator('[data-muse-stage="item"]').waitFor()
    await page.locator('[data-summary-rail]').waitFor()
    await page.locator('[data-muse-live-bar] [data-runbar="run"]').waitFor()
    assert.equal((await page.locator('[data-muse-live-bar] [data-runbar-state]').innerText()).trim(), "正在执行")
    await page.waitForFunction(() => /运行 cargo test/.test(document.querySelector('[data-muse-live-bar] [data-doing]')?.textContent ?? ""))
    assert.equal((await page.locator('[data-goal-heading]').innerText()).trim(), "目标")
    assert.equal((await page.locator('[data-activity-heading]').innerText()).trim(), "活动")
    const itemBounds = await page.evaluate(() => {
      const pageBg = getComputedStyle(document.body).backgroundColor
      const goal = document.querySelector('[data-goal]')
      const rail = document.querySelector('[data-summary-rail]')
      const footer = document.querySelector('[data-item-footer]')
      return {
        goalBgDifferent: !!goal && getComputedStyle(goal).backgroundColor !== pageBg,
        railBgDifferent: !!rail && getComputedStyle(rail).backgroundColor !== pageBg,
        railBorder: !!rail && parseFloat(getComputedStyle(rail).borderLeftWidth) >= 1,
        footerBorder: !!footer && parseFloat(getComputedStyle(footer).borderTopWidth) >= 1,
      }
    })
    assert.deepEqual(itemBounds, { goalBgDifferent: true, railBgDifferent: true, railBorder: true, footerBorder: true })
    await noOverflow(page, "item desktop light")
    assert.equal(state.gitRequests.filter((id) => id === "ST-42").length, 0, "Git endpoint must NOT fire while summary rail is collapsed")
    if (shots) { await settle(page); await page.screenshot({ path: `${shots}/item-running-desktop-light.png` }) }

    // Nested session-layer subtasks render under collapsed SessionBlock on item page:
    // active/failed stay visible while >3 completed items fold behind toggle, and hover usage renders only when reported.
    const sesBlockSubs = page.locator('[data-session-block-subtasks="ses_1"]')
    await sesBlockSubs.waitFor()
    assert.equal(await sesBlockSubs.locator('[data-session-subtask="sub_s1_fail"]').count(), 1, "failed subtask must stay visible when collapsed")
    assert.equal(await sesBlockSubs.locator('[data-session-subtask="sub_s1_old"]').count(), 0, "4th completed subtask must fold initially")
    await sesBlockSubs.locator('[data-session-subtasks-fold="collapsed"]').click()
    await sesBlockSubs.locator('[data-session-subtask="sub_s1_old"]').waitFor()
    await sesBlockSubs.locator('[data-session-subtask="sub_s1_old"]').hover()
    const nestedTip = page.locator('[data-subtask-usage-hover="sub_s1_old"]')
    await nestedTip.waitFor()
    const nestedTipText = await nestedTip.innerText()
    assert.ok(nestedTipText.includes("1.5K") && nestedTipText.includes("$0.02"), `nested session subtask tooltip must show reported usage: ${nestedTipText}`)
    await sesBlockSubs.locator('[data-session-subtask="sub_s1_d2"]').hover()
    assert.equal(await page.locator('[data-subtask-usage-hover="sub_s1_d2"]').count(), 0, "unreported nested usage must stay hidden")

    // Muse live mascot poke interaction
    assert.equal(await page.locator('[data-muse-mascot="item"]').count(), 1)
    await page.locator('[data-muse-poke]').click()
    await page.locator('[data-muse-speech]').waitFor()

    // State action confirmation: Pause -> Cancel -> 0 calls; Escape -> 0 calls; Confirm -> executes pause
    await page.locator('[data-quick="pause"]').click()
    await page.locator('[data-confirm-dialog="pause"]').waitFor()
    if (shots) { await settle(page); await page.screenshot({ path: `${shots}/item-confirm-desktop-light.png` }) }
    await page.locator('[data-confirm-cancel]').click()
    await page.locator('[data-confirm-dialog="pause"]').waitFor({ state: "detached" })
    assert.equal(calls.length, 0, "cancel pause must send 0 API calls")

    await page.locator('[data-quick="pause"]').click()
    await page.locator('[data-confirm-dialog="pause"]').waitFor()
    await page.keyboard.press("Escape")
    await page.locator('[data-confirm-dialog="pause"]').waitFor({ state: "detached" })
    assert.equal(calls.length, 0, "Escape on pause confirm must send 0 API calls")

    await page.locator('[data-quick="pause"]').click()
    await page.locator('[data-confirm-ok="pause"]').click()
    await page.locator('[data-confirm-dialog="pause"]').waitFor({ state: "detached" })
    await page.waitForFunction(() => document.querySelector('[data-quick="pause"]')?.getAttribute("aria-label") === "继续")
    assert.deepEqual(calls.at(-1), { kind: "action", id: "ST-42", body: { action: "pause" } })

    // Resume confirmation: Cancel -> unchanged; Confirm -> executes resume
    const beforeResume = calls.length
    await page.locator('[data-quick="pause"]').click()
    await page.locator('[data-confirm-dialog="resume"]').waitFor()
    await page.locator('[data-confirm-cancel]').click()
    await page.locator('[data-confirm-dialog="resume"]').waitFor({ state: "detached" })
    assert.equal(calls.length, beforeResume, "cancel resume must send 0 API calls")

    await page.locator('[data-quick="pause"]').click()
    await page.locator('[data-confirm-ok="resume"]').click()
    await page.locator('[data-confirm-dialog="resume"]').waitFor({ state: "detached" })
    await page.waitForFunction(() => document.querySelector('[data-quick="pause"]')?.getAttribute("aria-label") === "暂停")
    assert.deepEqual(calls.at(-1), { kind: "action", id: "ST-42", body: { action: "resume" } })

    // Drop confirmation via ⋯ menu: Cancel -> 0 calls; Confirm -> executes drop (tested on ST-45 to keep ST-42 running)
    await page.goto(`${base}/#/items/ST-45`)
    await page.locator('[data-now]').waitFor()
    const beforeDrop = calls.length
    await page.locator('[data-item-more]').click()
    await page.locator('[data-quick="drop"]').click()
    await page.locator('[data-confirm-dialog="drop"]').waitFor()
    await page.locator('[data-confirm-cancel]').click()
    await page.locator('[data-confirm-dialog="drop"]').waitFor({ state: "detached" })
    assert.equal(calls.length, beforeDrop, "cancel drop must send 0 API calls")
    await page.locator('[data-item-more]').click()
    await page.locator('[data-quick="drop"]').click()
    await page.locator('[data-confirm-ok="drop"]').click()
    await page.locator('[data-confirm-dialog="drop"]').waitFor({ state: "detached" })
    assert.deepEqual(calls.at(-1), { kind: "action", id: "ST-45", body: { action: "drop" } })

    // DecisionCard ⋯ -> "放弃事项" inside MuseItemStage must confirm first
    await page.goto(`${base}/#/items/ST-DEC`)
    await page.locator('[data-decision-more="ST-DEC"]').waitFor()
    const beforeDecDrop = calls.length
    await page.locator('[data-decision-more="ST-DEC"]').click()
    await page.locator('[data-drop-item="ST-DEC"]').click()
    await page.locator('[data-confirm-dialog="drop"]').waitFor()
    await page.locator('[data-confirm-cancel]').click()
    await page.locator('[data-confirm-dialog="drop"]').waitFor({ state: "detached" })
    assert.equal(calls.length, beforeDecDrop, "cancelling DecisionCard drop must send 0 calls")
    await page.locator('[data-decision-more="ST-DEC"]').click()
    await page.locator('[data-drop-item="ST-DEC"]').click()
    await page.locator('[data-confirm-ok="drop"]').click()
    await page.locator('[data-confirm-dialog="drop"]').waitFor({ state: "detached" })
    assert.deepEqual(calls.at(-1), { kind: "action", id: "ST-DEC", body: { action: "drop" } })

    // ItemsView bulk pause & bulk drop must confirm first
    await page.goto(`${base}/#/items`)
    await page.locator('[data-select-mode]').click()
    await page.locator('[data-item-row="ST-42"]').click()
    const beforeBulk = calls.length
    await page.locator('[data-bulk="pause"]').click()
    await page.locator('[data-confirm-dialog="bulk_pause"]').waitFor()
    await page.locator('[data-confirm-cancel]').click()
    await page.locator('[data-confirm-dialog="bulk_pause"]').waitFor({ state: "detached" })
    assert.equal(calls.length, beforeBulk, "cancelling bulk pause must send 0 calls")
    await page.locator('[data-bulk="pause"]').click()
    await page.locator('[data-confirm-ok="bulk_pause"]').click()
    await page.locator('[data-confirm-dialog="bulk_pause"]').waitFor({ state: "detached" })
    await page.waitForFunction(() => !document.querySelector('[data-bulk-bar]'))
    assert.equal(calls.at(-1).kind, "bulk")
    assert.equal(calls.at(-1).body.op, "pause")

    // Bulk drop confirmation: cancel sends 0 calls; confirm posts { op: "drop" }
    await page.locator('[data-select-mode]').click()
    await page.locator('[data-items-group="drop"]').scrollIntoViewIfNeeded()
    await page.locator('[data-item-row="ST-45"]').click()
    const beforeBulkDrop = calls.length
    await page.locator('[data-bulk="drop"]').click()
    await page.locator('[data-confirm-dialog="bulk_drop"]').waitFor()
    await page.locator('[data-confirm-cancel]').click()
    await page.locator('[data-confirm-dialog="bulk_drop"]').waitFor({ state: "detached" })
    assert.equal(calls.length, beforeBulkDrop, "cancelling bulk drop must send 0 calls")
    await page.locator('[data-bulk="drop"]').click()
    await page.locator('[data-confirm-ok="bulk_drop"]').click()
    await page.locator('[data-confirm-dialog="bulk_drop"]').waitFor({ state: "detached" })
    await page.waitForFunction(() => !document.querySelector('[data-bulk-bar]'))
    assert.equal(calls.at(-1).kind, "bulk")
    assert.equal(calls.at(-1).body.op, "drop")

    // B1 regression test: item with running workflow — scroll to middle BEFORE /workflow resolves ->
    // workbench auto-opens -> same DOM scroller stays mounted, scrollTop preserved, composer draft preserved!
    let releaseWf = () => {}
    state.wfHold = new Promise((resolve) => { releaseWf = resolve })
    await page.goto(`${base}/#/items/ST-WF`)
    await page.locator('[data-summary-rail]').waitFor()
    await page.locator('[data-composer="item"] textarea').fill("B1 保留草稿验证")
    const b1Before = await page.evaluate(() => {
      const worklog = document.querySelector("[data-worklog]")
      let scroller = worklog?.parentElement
      while (scroller && scroller.scrollHeight <= scroller.clientHeight + 50) scroller = scroller.parentElement
      if (!scroller) return { ok: false, top: 0 }
      window.__b1Scroller = scroller
      scroller.scrollTop = 420
      return { ok: scroller.scrollTop > 300, top: scroller.scrollTop }
    })
    assert.equal(b1Before.ok, true, `B1 setup scroll should reach middle (${JSON.stringify(b1Before)})`)
    releaseWf()
    state.wfHold = null
    await page.locator('[data-workbench-workflow="wf_run_1"]').waitFor()
    const b1After = await page.evaluate(() => {
      const worklog = document.querySelector("[data-worklog]")
      let scroller = worklog?.parentElement
      while (scroller && scroller.scrollHeight <= scroller.clientHeight + 50) scroller = scroller.parentElement
      const draft = document.querySelector('[data-composer="item"] textarea')?.value ?? ""
      return { sameNode: scroller === window.__b1Scroller, top: scroller?.scrollTop ?? 0, draft }
    })
    assert.equal(b1After.sameNode, true, "B1: auto-opening workbench must NOT remount the scroll container")
    assert.ok(b1After.top > 300, `B1: auto-opening workbench must preserve scrollTop (got ${b1After.top})`)
    assert.equal(b1After.draft, "B1 保留草稿验证", "B1: auto-opening workbench must preserve composer draft")

    // Workflow subtasks visible directly on parent item page (waitingSubtasks headline, quiet UI, waiting, queued, title legibility, live child SSE, click-through + child back-link)
    const wfSubtasks = page.locator('[data-wf-subtasks="wf_run_1"]')
    await wfSubtasks.waitFor()
    const stageText = await page.locator('[data-now]').innerText()
    assert.ok(stageText.includes("等子任务完成"), `parent stage must show 等子任务完成 instead of idle, got: ${stageText}`)
    assert.ok(!stageText.includes("没有在运行") && !stageText.includes("它停下了"), `parent stage must NOT say stopped/idle while subtasks run: ${stageText}`)
    assert.equal(await page.locator('[data-muse-stage="item"] .dot-running').count(), 1, "waitingSubtasks headline must render breathing running dot")
    assert.equal(await page.locator('[data-muse-live-bar] [data-runbar]').count(), 0, "waitingSubtasks with idle parent session must NOT render RunBar (e.g. 本回合已完成)")
    assert.equal(await page.locator('[data-wf-subtasks="wf_run_1"] .ui-pac__model').count(), 0, "subtask rows must hide permanent model names per Quiet UI rule 4")
    assert.equal(await page.locator('[data-wf-review-gate]').count(), 1, "review gate must appear only once when workbench workflow tab is open")
    const wfSubtasksText = await wfSubtasks.innerText()
    assert.ok(wfSubtasksText.includes("开发 Bot"), "parent item subtasks must show worker bot name")
    assert.ok(wfSubtasksText.includes("复核 Bot"), "parent item subtasks must show reviewer/qa bot name")
    assert.ok(wfSubtasksText.includes("已补齐有界退避 worker 与单元测试"), "completed subtask must show result summary")
    assert.ok(wfSubtasksText.includes("正在压测 1000 并发取消语义"), "running subtask must show live progress")
    assert.ok(!wfSubtasksText.includes("计划 0/3"), "running child with 2/3 plan must never regress to 0/3")
    const wfNestedSessions = wfSubtasks.locator('[data-wf-subtask-sessions="ST-45"]')
    await wfNestedSessions.waitFor()
    assert.equal(await wfNestedSessions.locator('[data-session-subtask="sub_wf_child_1"]').count(), 1, "two-layer child session subagent must nest under workflow child")
    assert.equal(await wfNestedSessions.locator('[data-session-subtask="sub_wf_child_2"]').count(), 1, "two-layer child session background task must nest under workflow child")

    // Waiting subtask shows 等待中 (not 执行中)
    const waitRow = page.locator('[data-wf-subtask="c_wait"]')
    await waitRow.waitFor()
    assert.equal(await waitRow.getAttribute("data-wf-subtask-state"), "waiting")
    const waitText = await waitRow.innerText()
    assert.ok(waitText.includes("等待中"), `waiting row must display 等待中, got: ${waitText}`)
    assert.ok(!waitText.includes("执行中"), `waiting row must not display 执行中, got: ${waitText}`)

    // Queued subtask shows 排队中 at most once and omits redundant 待派发
    const queuedRowText = await page.locator('[data-wf-subtask="c_rev"]').innerText()
    assert.equal(queuedRowText.split("排队中").length - 1, 1, `queued row must not repeat 排队中 twice: ${queuedRowText}`)
    assert.ok(!queuedRowText.includes("待派发"), `queued row must not repeat 待派发 beside 排队中: ${queuedRowText}`)

    // At 1440px with workbench open, long subtask titles stay readable (not clipped to ~5 chars)
    const implTitleBox = await page.locator('[data-wf-subtask="c_impl"] .ui-pac__name-text').boundingBox()
    assert.ok(implTitleBox && implTitleBox.width >= 90, `subtask title should stay legible at 1440px with workbench open (width=${implTitleBox?.width})`)

    await page.locator('[data-wf-subtask-child="ST-42"]').click()
    await page.waitForFunction(() => location.hash.startsWith("#/items/ST-42"))
    await page.locator('[data-parent-item="ST-WF"]').waitFor()
    assert.match(await page.locator('[data-parent-item="ST-WF"]').innerText(), /ST-WF/)
    await page.locator('[data-parent-item="ST-WF"]').click()
    await page.waitForFunction(() => location.hash.startsWith("#/items/ST-WF"))
    await page.locator('[data-wf-subtasks="wf_run_1"]').waitFor()

    // Child-item SSE event triggers live /workflow refetch on the parent item page
    const childSsePage = await browser.newPage({ locale: "zh-CN", viewport: { width: 1440, height: 900 }, colorScheme: "light", reducedMotion: "reduce" })
    childSsePage.setDefaultTimeout(10000)
    childSsePage.on("pageerror", (e) => errors.push(`child-sse: ${e.message}`))
    const sseState = buildState()
    await mountRoute(childSsePage, sseState, calls, "light", { mockSse: true })
    await childSsePage.goto(`${base}/#/items/ST-WF`)
    await childSsePage.locator('[data-wf-subtask="c_test"]').waitFor()
    const wfReqBefore = sseState.wfRequests
    sseState.wfActive = structuredClone(sseState.wfActive)
    sseState.wfActive.run.attempts[2].child_progress = "SSE 实时推进：第 3/3 项基准完成"
    await childSsePage.evaluate(() => {
      window.__emitSse({
        type: "patch",
        rev: 2,
        ops: [{ type: "item", id: "ST-45" }],
      })
    })
    await childSsePage.waitForFunction((prev) => document.body.innerText.includes("SSE 实时推进：第 3/3 项基准完成"), wfReqBefore)
    assert.ok(sseState.wfRequests > wfReqBefore, "child item SSE event must refetch /api/items/ST-WF/workflow")
    await childSsePage.close()

    // Pending tool-call permission on running session shows amber 等你批准 + verbatim command (not 正在执行), then switches to 正在执行 after approval
    const permPage = await browser.newPage({ locale: "zh-CN", viewport: { width: 1440, height: 900 }, colorScheme: "light", reducedMotion: "reduce" })
    permPage.setDefaultTimeout(10000)
    permPage.on("pageerror", (e) => errors.push(`perm-page: ${e.message}`))
    const permState = buildState()
    await mountRoute(permPage, permState, calls, "light", { mockSse: true })
    await permPage.goto(`${base}/#/items/ST-PERM`)
    const itemPermBar = permPage.locator('[data-muse-live-bar] [data-runbar="wait"][data-runbar-wait-kind="permission"]')
    await itemPermBar.waitFor()
    assert.equal(await permPage.locator('[data-muse-live-bar] [data-runbar="run"]').count(), 0)
    assert.equal((await itemPermBar.locator("[data-runbar-state]").innerText()).trim(), "等你批准")
    const itemPermCmd = await itemPermBar.locator("[data-doing]").innerText()
    const itemPermTitle = (await itemPermBar.locator("[data-doing]").getAttribute("title")) ?? ""
    assert.match(itemPermCmd, /git push origin steve\/st-263 --token tok_demo_263/)
    assert.match(itemPermTitle, /git push origin steve\/st-263 --token tok_demo_263/)

    await permPage.goto(`${base}/#/sessions/ses_perm`)
    const sessPermBar = permPage.locator('[data-session-footer] [data-runbar="wait"][data-runbar-wait-kind="permission"]')
    await sessPermBar.waitFor()
    assert.equal((await sessPermBar.locator("[data-runbar-state]").innerText()).trim(), "等你批准")
    const sessPermCmd = await sessPermBar.locator("[data-doing]").innerText()
    assert.match(sessPermCmd, /git push origin steve\/st-263 --token tok_demo_263/)

    await permPage.goto(`${base}/#/items/ST-PERM`)
    await itemPermBar.waitFor()
    const permDecideResp = permPage.waitForResponse(
      (res) => res.url().endsWith("/api/decisions/dec_perm") && res.request().method() === "POST" && res.status() === 200,
    )
    await permPage.locator('[data-decision-id="dec_perm"] [data-allow]').click()
    await permDecideResp
    assert.equal(permState.permResolved, true)
    const permItemUpdated = permState.items.get("ST-PERM")
    await permPage.evaluate(({ rev, item }) => {
      window.__emitSse({
        type: "patch",
        rev,
        ops: [
          { type: "decision", op: "remove", id: "dec_perm" },
          { type: "item", op: "upsert", id: "ST-PERM", view: item },
        ],
      })
    }, { rev: permState.rev + 1, item: permItemUpdated })
    await permPage.locator('[data-decision-id="dec_perm"]').waitFor({ state: "detached" })
    assert.equal(await permPage.locator('[data-decision-id="dec_perm"]').count(), 0)
    const itemExecAfter = permPage.locator('[data-muse-live-bar] [data-runbar="run"]')
    await itemExecAfter.waitFor()
    assert.equal((await itemExecAfter.locator("[data-runbar-state]").innerText()).trim(), "正在执行")
    await permPage.waitForFunction(() => (document.querySelector('[data-muse-live-bar] [data-doing]')?.textContent ?? "").includes("tok_post_99"))
    const execText = await itemExecAfter.locator("[data-doing]").innerText()
    const execTitle = (await itemExecAfter.locator("[data-doing]").getAttribute("title")) ?? ""
    assert.match(execText, /Bearer tok_post_99.*token=url_tok_99/)
    assert.match(execTitle, /Bearer tok_post_99.*token=url_tok_99/)
    await permPage.close()

    // Rejected review subtask shows 未通过 with rejected state (NOT 已完成), and uses attempt.bot_id ("复核 Bot")
    await page.goto(`${base}/#/items/ST-WF-REJECTED`)
    await page.locator('[data-wf-subtasks="wf_run_rej"]').waitFor()
    const rejRow = page.locator('[data-wf-subtask="c_rej_r"]')
    assert.equal(await rejRow.getAttribute("data-wf-subtask-state"), "rejected")
    const rejRowText = await rejRow.innerText()
    assert.ok(rejRowText.includes("未通过"), `rejected review must display 未通过: ${rejRowText}`)
    assert.ok(!rejRowText.includes("已完成"), `rejected review must not display 已完成: ${rejRowText}`)
    assert.ok(rejRowText.includes("复核 Bot"), `rejected review must display attempt reviewer bot name: ${rejRowText}`)
    assert.ok(rejRowText.includes("发现 2 处阻断问题"), `rejected review must display summary: ${rejRowText}`)

    // Completed workflow stays visible on parent item page even when workbench stays collapsed
    await page.goto(`${base}/#/items/ST-WF-DONE`)
    await page.locator('[data-summary-rail]').waitFor()
    await page.locator('[data-wf-subtasks="wf_run_done"]').waitFor()
    const wfDoneText = await page.locator('[data-wf-subtasks="wf_run_done"]').innerText()
    assert.ok(wfDoneText.includes("已通过"), "completed review subtask must display approved badge")
    assert.ok(wfDoneText.includes("复核 Bot"), "completed review subtask must display reviewer bot name even when child item bot differs")
    assert.ok(wfDoneText.includes("边界检查完备，允许合入"), "completed review subtask must display summary")
    await page.locator('[data-wf-run-result]').waitFor()

    // Return to ST-WF for Done confirmation check
    await page.goto(`${base}/#/items/ST-WF`)
    await page.locator('[data-workbench-workflow="wf_run_1"]').waitFor()

    // Done confirmation: Cancel -> 0 calls; Confirm -> executes finish (tested on ST-WF)
    const beforeDone = calls.length
    await page.locator('[data-quick="done"]').click()
    await page.locator('[data-confirm-dialog="done"]').waitFor()
    await page.locator('[data-confirm-cancel]').click()
    await page.locator('[data-confirm-dialog="done"]').waitFor({ state: "detached" })
    assert.equal(calls.length, beforeDone, "cancel markDone must send 0 API calls")
    await page.locator('[data-quick="done"]').click()
    await page.locator('[data-confirm-ok="done"]').click()
    await page.locator('[data-confirm-dialog="done"]').waitFor({ state: "detached" })
    assert.equal(calls.at(-1).kind, "lifecycle")
    assert.equal(calls.at(-1).id, "ST-WF")
    assert.equal(calls.at(-1).body.command, "finish")

    // Expand Git workbench tab: summary is bounded, file diffs load lazily on click/tab open, quote ref & close tab
    await page.goto(`${base}/#/items/ST-42`)
    await page.locator('[data-summary-rail]').waitFor()
    await page.locator('[data-workbench-launch="git"]').click()
    await page.locator('[data-workbench-git="ready"]').waitFor()
    assert.ok(state.gitRequests.includes("ST-42"), "Git endpoint fires when Git tab opens")
    await page.locator('[data-git-file="src/worker.rs"]').waitFor()
    assert.equal(state.gitDiffRequests.length, 0, "Single-file diff MUST NOT fetch eagerly before user opens a file")
    await page.locator('[data-git-file="src/worker.rs"] [data-git-file-toggle]').click()
    await page.waitForFunction(() => document.querySelector('[data-git-file="src/worker.rs"]')?.textContent?.includes("MAX_RETRY_MS"))
    const diffRequestsAfterExpand = state.gitDiffRequests.filter((r) => r.id === "ST-42" && r.path === "src/worker.rs").length
    assert.ok(diffRequestsAfterExpand >= 1, "Clicking file row fetches single-file diff on demand")
    assert.equal(state.gitDiffRequests.filter((r) => r.id === "ST-42" && r.path === "src/queue_test.rs").length, 0, "Unopened file MUST NOT fetch diff")
    if (shots) { await settle(page); await page.screenshot({ path: `${shots}/item-workbench-git-desktop-light.png` }) }
    await page.locator('[data-git-file="src/worker.rs"] [data-git-open-tab]').click()
    await page.locator('[data-diff-tab="src/worker.rs"]').waitFor()
    await page.waitForFunction(() => document.querySelector('[data-diff-tab="src/worker.rs"]')?.textContent?.includes("MAX_RETRY_MS"))
    assert.equal(
      state.gitDiffRequests.filter((r) => r.id === "ST-42" && r.path === "src/worker.rs").length,
      diffRequestsAfterExpand,
      "Opening diff tab reuses cached diff for same head without extra /git/diff call",
    )
    await page.locator('[data-diff-tab="src/worker.rs"] button').click()
    await page.locator('[data-composer-ref]').waitFor()
    await page.waitForFunction(() => document.activeElement?.tagName === "TEXTAREA")
    await page.evaluate(() => (document.activeElement)?.blur?.())
    await page.waitForFunction(() => document.activeElement?.tagName !== "TEXTAREA")
    await page.keyboard.press("Escape")
    await page.locator('[data-workbench-tab="git"][aria-selected="true"]').waitFor()
    await page.locator('[data-workbench-git="ready"]').waitFor()
    assert.equal(await page.locator('[data-diff-tab="src/worker.rs"]').count(), 0)
    await page.locator('[data-workbench-collapse]').click()
    await page.locator('[data-summary-rail]').waitFor()

    // Large / truncated branch + oversized single-file diff notice
    await page.goto(`${base}/#/items/ST-LARGE`)
    await page.locator('[data-workbench-launch="git"]').click()
    await page.locator('[data-git-truncated]').waitFor()
    const truncText = await page.locator('[data-git-truncated]').innerText()
    assert.match(truncText, /528[\s\S]*527/)
    assert.match(truncText, /206[\s\S]*204/)
    await page.locator('[data-git-file="src/oversized.rs"] [data-git-file-toggle]').click()
    await page.locator('[data-diff-truncated="src/oversized.rs"]').waitFor()
    await page.waitForFunction(() => document.querySelector('[data-git-file="src/oversized.rs"]')?.textContent?.includes("new_generated_table"))

    // Merged branch state
    await page.goto(`${base}/#/items/ST-MERGED`)
    await page.locator('[data-workbench-launch="git"]').click()
    await page.locator('[data-git-empty="merged"]').waitFor()
    await page.locator('[data-git-merged]').waitFor()

    // Unavailable reason + explicit Retry (?refresh=1) recovery
    await page.goto(`${base}/#/items/ST-UNAVAIL`)
    await page.locator('[data-workbench-launch="git"]').click()
    await page.locator('[data-git-empty="unavailable"]').waitFor()
    assert.match(await page.locator('[data-git-empty="unavailable"]').innerText(), /git output exceeded MAX_FRAME/)
    await page.locator('[data-workbench-retry="git"]').click()
    await page.locator('[data-workbench-git="ready"]').waitFor()
    assert.ok(state.gitRefreshRequests.includes("ST-UNAVAIL"), "Retry must bypass cache via ?refresh=1")
    await page.locator('[data-git-file="src/worker.rs"]').waitFor()

    // Outdated node status + explicit Retry (?refresh=1) recovery
    await page.goto(`${base}/#/items/ST-OUTDATED`)
    await page.locator('[data-workbench-launch="git"]').click()
    await page.locator('[data-git-empty="node_outdated"]').waitFor()
    assert.match(
      await page.locator('[data-git-empty="node_outdated"]').innerText(),
      /too old|过旧|upgrade|升级/i,
    )
    await page.locator('[data-workbench-retry="git"]').click()
    await page.locator('[data-workbench-git="ready"]').waitFor()
    assert.ok(
      state.gitRefreshRequests.includes("ST-OUTDATED"),
      "Outdated node Retry must bypass cache via ?refresh=1",
    )
    await page.locator('[data-git-file="src/worker.rs"]').waitFor()

    // Offline transcript fallback list + opening recorded transcript hunk without /git/diff call
    await page.goto(`${base}/#/items/ST-FALLBACK`)
    await page.locator('[data-workbench-launch="git"]').click()
    await page.locator('[data-git-fallback="offline"]').waitFor()
    await page.locator('[data-git-file="src/fallback.rs"]').waitFor()
    const diffCallsBeforeFb = state.gitDiffRequests.length
    await page.locator('[data-git-file="src/fallback.rs"] [data-git-file-toggle]').click()
    await page.locator('[data-diff-transcript-fallback="src/fallback.rs"]').waitFor()
    await page.waitForFunction(() => document.querySelector('[data-git-file="src/fallback.rs"]')?.textContent?.includes("MAX_TIMEOUT_MS"))
    assert.equal(state.gitDiffRequests.length, diffCallsBeforeFb, "Offline fallback diff must use session transcript without live /git/diff call")

    // Git clean vs error states: never conflate clean or error with no_workspace
    await page.goto(`${base}/#/items/ST-CLEAN`)
    await page.locator('[data-workbench-launch="git"]').click()
    await page.locator('[data-git-empty="ready"]').waitFor()
    assert.match(await page.locator('[data-git-empty="ready"]').innerText(), /没有代码改动/)
    await page.goto(`${base}/#/items/ST-GITERR`)
    await page.locator('[data-workbench-launch="git"]').click()
    await page.locator('[data-git-error]').waitFor()
    assert.match(await page.locator('[data-git-error]').innerText(), /加载失败/)
    assert.match(await page.locator('[data-git-error]').innerText(), /node rpc timeout/)
    assert.equal(await page.locator('[data-workbench-retry="git"]').count(), 1)

    // Scroll long virtualized worklog -> jump into Session -> verify SINGLE live mascot & explicit "回到事项" -> return & restore scroll
    await page.goto(`${base}/#/items/ST-42`)
    await page.locator('[data-summary-rail]').waitFor()
    const scrollInfo = await page.evaluate(() => {
      const worklog = document.querySelector("[data-worklog]")
      let scroller = worklog?.parentElement
      while (scroller && scroller.scrollHeight <= scroller.clientHeight + 50) scroller = scroller.parentElement
      if (!scroller) return { ok: false, top: 0, rendered: 0 }
      scroller.scrollTop = 420
      return { ok: scroller.scrollTop > 100, top: scroller.scrollTop, rendered: worklog.querySelectorAll("[data-index]").length }
    })
    assert.equal(scrollInfo.ok, true, `ST-42 long worklog should scroll (${JSON.stringify(scrollInfo)})`)
    assert.ok(scrollInfo.rendered > 0 && scrollInfo.rendered < 52, `ST-42 worklog uses VirtualList windowing (rendered=${scrollInfo.rendered})`)

    await page.locator('[data-item-session="ses_2"] a').click()
    await page.locator('[data-session-muse-header]').waitFor()
    await page.locator('[data-session-panel]').waitFor()
    await page.locator('[data-session-footer] [data-runbar="run"]').waitFor()
    assert.equal((await page.locator('[data-session-footer] [data-runbar-state]').innerText()).trim(), "正在执行")
    await page.waitForFunction(() => /运行 cargo test/.test(document.querySelector('[data-session-footer] [data-doing]')?.textContent ?? ""))
    assert.equal(await page.evaluate(() => { const el = document.querySelector('[data-session-footer]'); return !!el && parseFloat(getComputedStyle(el).borderTopWidth) >= 1 }), true, "SessionView footer keeps visible top hairline boundary")
    assert.equal(await page.locator('[data-muse-mascot="session"]').count(), 1, "SessionView renders exactly ONE live mascot header")
    assert.equal(await page.locator('[data-transcript] [data-muse-mascot]').count(), 0, "Transcript renders ZERO duplicate mascots")
    assert.equal(await page.locator('[data-session-panel-body] .bg-card, [data-session-panel-body] .shadow-\\[var\\(--lift\\)\\]').count(), 0, "SessionPanel keeps zero cards")
    const backLink = page.locator('[data-session-back-item="ST-42"]')
    await backLink.waitFor()
    assert.match(await backLink.innerText(), /回到事项[\s\S]*ST-42[\s\S]*重构导出任务的异步队列与重试退避/)
    await noOverflow(page, "session desktop light")
    if (shots) { await settle(page); await page.screenshot({ path: `${shots}/session-desktop-light.png` }) }

    // B1 on SessionView: expanding/collapsing workbench must NOT remount SessionMuseHeader
    await page.evaluate(() => { window.__sessHeader = document.querySelector('[data-session-muse-header]') })
    await page.locator('[data-session-rail-tab="git"]').click()
    await page.locator('[data-workbench="session"]').waitFor()
    assert.equal(await page.evaluate(() => document.querySelector('[data-session-muse-header]') === window.__sessHeader), true, "B1: toggling session workbench must not remount stream")
    await page.locator('[data-workbench-collapse]').click()
    assert.equal(await page.evaluate(() => document.querySelector('[data-session-muse-header]') === window.__sessHeader), true, "B1: collapsing session workbench must not remount stream")

    // Sibling session pill switch
    await page.locator('[data-sibling-session="ses_1"]').click()
    await page.waitForFunction(() => location.hash === "#/sessions/ses_1")
    await page.locator('[data-sibling-session="ses_2"]').click()
    await page.waitForFunction(() => location.hash === "#/sessions/ses_2")

    // Return to ST-42 via explicit "回到事项" control and verify scroll position restored
    await page.locator('[data-session-back-item="ST-42"]').click()
    await page.locator('[data-muse-stage="item"]').waitFor()
    await page.waitForFunction(() => {
      const worklog = document.querySelector("[data-worklog]")
      let scroller = worklog?.parentElement
      while (scroller && scroller.scrollHeight <= scroller.clientHeight + 50) scroller = scroller.parentElement
      return !!scroller && scroller.scrollTop > 100
    })

    // Closed items: done & fail offer explicit "开新一轮" behind confirmation; drop & archived do NOT
    await page.goto(`${base}/#/items/ST-DONE`)
    await page.locator('[data-closed-cycle-composer]').waitFor()
    assert.equal(await page.locator('[data-composer="item"]').count(), 0, "done item replaces regular composer with explicit new-cycle composer")
    await page.locator('[data-closed-cycle-input]').fill("补充移动端截图回归")
    if (shots) { await settle(page); await page.screenshot({ path: `${shots}/item-closed-cycle-desktop-light.png` }) }

    const beforeCycle = calls.length
    await page.locator('[data-closed-cycle-submit]').click()
    await page.locator('[data-confirm-dialog="new_cycle"]').waitFor()
    assert.match(await page.locator('[data-confirm-dialog="new_cycle"]').innerText(), /补充移动端截图回归/)
    await page.locator('[data-confirm-cancel]').click()
    await page.locator('[data-confirm-dialog="new_cycle"]').waitFor({ state: "detached" })
    assert.equal(calls.length, beforeCycle, "cancel new_cycle must send 0 API calls")

    await page.locator('[data-closed-cycle-submit]').click()
    await page.locator('[data-confirm-ok="new_cycle"]').click()
    await page.locator('[data-confirm-dialog="new_cycle"]').waitFor({ state: "detached" })
    assert.equal(calls.at(-1).kind, "lifecycle")
    assert.equal(calls.at(-1).id, "ST-DONE")
    assert.equal(calls.at(-1).body.command, "new_cycle")
    assert.equal(calls.at(-1).body.goal, "补充移动端截图回归")

    await page.goto(`${base}/#/items/ST-FAIL`)
    await page.locator('[data-closed-cycle-composer]').waitFor()

    await page.goto(`${base}/#/items/ST-DROP`)
    await page.locator('[data-closed-notice="dropped"]').waitFor()
    assert.equal(await page.locator('[data-closed-cycle-composer]').count(), 0, "dropped item must not offer new-cycle composer")

    await page.goto(`${base}/#/items/ST-ARCH`)
    await page.locator('[data-closed-notice="archived"]').waitFor()
    assert.equal(await page.locator('[data-closed-cycle-composer]').count(), 0, "archived item must not offer new-cycle composer")

    await page.close()
  }

  /* ── 2. Desktop 1440px Dark: Running Item, Dynamic Workflow Auto-Expanded Workbench, Session Dark ── */
  {
    const state = buildState(), calls = []
    const page = await browser.newPage({ locale: "zh-CN", viewport: { width: 1440, height: 900 }, colorScheme: "dark", reducedMotion: "reduce" })
    page.setDefaultTimeout(10000)
    page.on("pageerror", (e) => errors.push(`desktop-dark: ${e.message}`))
    await mountRoute(page, state, calls, "dark")

    await page.goto(`${base}/#/items/ST-42`)
    await page.locator('[data-summary-rail]').waitFor()
    await noOverflow(page, "item desktop dark")
    if (shots) { await settle(page); await page.screenshot({ path: `${shots}/item-running-desktop-dark.png` }) }

    // Deps tab in dark mode: verify Chinese copy without English parentheticals & theme CSS vars
    await page.locator('[data-workbench-launch="deps"]').click()
    await page.locator('[data-workbench-deps]').waitFor()
    const depsText = await page.locator('[data-workbench-deps]').innerText()
    assert.ok(!depsText.includes("Blocked by") && !depsText.includes("Blocks"), `zh-CN deps pane should drop English parentheticals: ${depsText}`)
    if (shots) { await settle(page); await page.screenshot({ path: `${shots}/item-workbench-deps-desktop-dark.png` }) }

    await page.goto(`${base}/#/items/ST-WF`)
    await page.locator('[data-workbench-workflow="wf_run_1"]').waitFor()
    await noOverflow(page, "workflow desktop dark")
    if (shots) { await settle(page); await page.screenshot({ path: `${shots}/item-workbench-workflow-desktop-dark.png` }) }

    await page.goto(`${base}/#/sessions/ses_2`)
    await page.locator('[data-session-muse-header]').waitFor()
    await noOverflow(page, "session desktop dark")
    if (shots) { await settle(page); await page.screenshot({ path: `${shots}/session-desktop-dark.png` }) }
    await page.close()
  }

  /* ── 2b. Handoff make_bot_default: only instance admin can update main Bot (steve) defaults ── */
  {
    // 1) Non-admin on main Bot item ST-WF: checkbox locked with explanation, submit omits make_bot_default
    const nonAdminState = buildState(), nonAdminCalls = []
    nonAdminState.owner = false
    const page = await browser.newPage({ locale: "zh-CN", viewport: { width: 1440, height: 900 }, reducedMotion: "reduce" })
    page.setDefaultTimeout(10000)
    page.on("pageerror", (e) => { console.error("pageerror:", e); errors.push(`handoff-non-admin: ${e.message}`) })
    await mountRoute(page, nonAdminState, nonAdminCalls, "light")

    await page.goto(`${base}/#/items/ST-WF`)
    await page.locator('[data-item-more]').waitFor()
    await page.locator('[data-item-more]').click()
    await page.locator('[data-item-handoff]').click()
    await page.locator('[data-mode="harness"]').waitFor()
    await page.locator('[data-mode="harness"]').click()

    const defaultRow = page.locator('[data-handoff-make-default]')
    await defaultRow.waitFor()
    assert.equal(await defaultRow.getAttribute('data-locked'), 'true', 'non-admin main Bot handoff default checkbox must be locked')
    const defaultCheckbox = defaultRow.locator('input[type="checkbox"]')
    assert.equal(await defaultCheckbox.isDisabled(), true, 'non-admin main Bot handoff default checkbox must be disabled')
    assert.equal(await defaultCheckbox.isChecked(), false)
    const ownerOnlyNote = page.locator('[data-handoff-make-default-note="owner-only"]')
    await ownerOnlyNote.waitFor()
    assert.match(await ownerOnlyNote.innerText(), /仅实例管理员/)
    await defaultRow.click({ force: true })
    assert.equal(await defaultCheckbox.isChecked(), false, 'locked checkbox must stay unchecked when clicked')
    if (shots) { await settle(page); await page.screenshot({ path: `${shots}/handoff-steve-non-admin.png` }) }

    await page.locator('[data-testid="handoff-go"]').click()
    await defaultRow.waitFor({ state: 'detached' })
    const wfHandoffCall = nonAdminCalls.find((c) => c.kind === 'handoff' && c.id === 'ST-WF')
    assert.ok(wfHandoffCall, 'non-admin item handoff must still succeed')
    assert.equal(wfHandoffCall.body.make_bot_default, undefined, 'non-admin handoff payload must omit make_bot_default')

    // 2) Non-admin on non-main Bot item ST-42 (dev): checkbox remains enabled
    await page.goto(`${base}/#/items/ST-42`)
    await page.locator('[data-item-more]').waitFor()
    await page.locator('[data-item-more]').click()
    await page.locator('[data-item-handoff]').click()
    await page.locator('[data-mode="harness"]').waitFor()
    await page.locator('[data-mode="harness"]').click()
    const devRow = page.locator('[data-handoff-make-default]')
    await devRow.waitFor()
    assert.equal(await devRow.getAttribute('data-locked'), null, 'non-admin non-main Bot handoff default checkbox must stay unlocked')
    assert.equal(await devRow.locator('input[type="checkbox"]').isDisabled(), false, 'non-admin non-main Bot handoff default checkbox must be enabled')
    assert.equal(await page.locator('[data-handoff-make-default-note="owner-only"]').count(), 0)
    await page.close()

    // 3) Instance admin on main Bot item ST-WF: checkbox remains enabled
    const adminState = buildState(), adminCalls = []
    adminState.owner = true
    const adminPage = await browser.newPage({ locale: "zh-CN", viewport: { width: 1440, height: 900 }, reducedMotion: "reduce" })
    adminPage.setDefaultTimeout(10000)
    adminPage.on("pageerror", (e) => { console.error("pageerror:", e); errors.push(`handoff-admin: ${e.message}`) })
    await mountRoute(adminPage, adminState, adminCalls, "light")

    await adminPage.goto(`${base}/#/items/ST-WF`)
    await adminPage.locator('[data-item-more]').waitFor()
    await adminPage.locator('[data-item-more]').click()
    await adminPage.locator('[data-item-handoff]').click()
    await adminPage.locator('[data-mode="harness"]').waitFor()
    await adminPage.locator('[data-mode="harness"]').click()
    const adminRow = adminPage.locator('[data-handoff-make-default]')
    await adminRow.waitFor()
    assert.equal(await adminRow.getAttribute('data-locked'), null, 'admin main Bot handoff default checkbox must stay unlocked')
    const adminCheckbox = adminRow.locator('input[type="checkbox"]')
    assert.equal(await adminCheckbox.isDisabled(), false, 'admin main Bot handoff default checkbox must be enabled')
    assert.equal(await adminPage.locator('[data-handoff-make-default-note="owner-only"]').count(), 0)
    await adminCheckbox.check()
    assert.equal(await adminCheckbox.isChecked(), true)
    await adminPage.close()
  }

  /* ── 3. Mobile 390px Light & Dark: Top Chips, 5-Tab Bar, Properties Bottom Sheet, Action Confirmations, Single-Mascot Session ── */
  for (const theme of ["light", "dark"]) {
    const state = buildState(), calls = []
    const page = await browser.newPage({ locale: "zh-CN", viewport: { width: 390, height: 844 }, colorScheme: theme, hasTouch: true, reducedMotion: "reduce" })
    page.setDefaultTimeout(10000)
    page.on("pageerror", (e) => errors.push(`mobile-${theme}: ${e.message}`))
    await mountRoute(page, state, calls, theme)

    await page.goto(`${base}/#/items/ST-42`)
    await page.locator('[data-mobile-item-tabs]').waitFor()
    await page.locator('[data-muse-stage="item"]').waitFor()
    await noOverflow(page, `item mobile ${theme}`)
    if (shots && theme === "light") { await settle(page); await page.screenshot({ path: `${shots}/item-running-mobile-light.png` }) }

    // Mobile properties bottom sheet: single entry point (no duplicate top-right info icon)
    assert.equal(await page.locator('[data-item-props-trigger]').count(), 0, "no duplicate mobile info icon button")
    await page.locator('[data-mobile-props-chip]').click()
    await page.locator('[data-item-props-sheet]').waitFor()
    await page.keyboard.press("Escape")
    await page.locator('[data-item-props-sheet]').waitFor({ state: "detached" })

    // Mobile 5-tab direct switch (Git + Deps)
    await page.locator('[data-mobile-item-tabs] [data-seg="git"]').click()
    await page.locator('[data-workbench-git="ready"]').waitFor()
    await noOverflow(page, `item mobile git ${theme}`)
    await page.locator('[data-mobile-item-tabs] [data-seg="deps"]').click()
    await page.locator('[data-workbench-deps]').waitFor()
    await page.locator('[data-mobile-item-tabs] [data-seg="live"]').click()
    await page.locator('[data-muse-stage="item"]').waitFor()

    // Mobile state-action confirmation: Cancel -> 0 calls; Confirm -> executes
    await page.locator('[data-quick="pause"]').click()
    const dlg = page.locator('[data-confirm-dialog="pause"]')
    await dlg.waitFor()
    const box = await dlg.boundingBox()
    assert.ok(box && box.width <= 390, `mobile confirm dialog fits 390px (${JSON.stringify(box)})`)
    if (shots && theme === "dark") { await settle(page); await page.screenshot({ path: `${shots}/item-confirm-mobile-dark.png` }) }
    await page.locator('[data-confirm-cancel]').click()
    await dlg.waitFor({ state: "detached" })
    assert.equal(calls.length, 0, `mobile ${theme} cancel pause sends 0 calls`)

    await page.locator('[data-quick="pause"]').click()
    await page.locator('[data-confirm-ok="pause"]').click()
    await dlg.waitFor({ state: "detached" })
    assert.deepEqual(calls.at(-1), { kind: "action", id: "ST-42", body: { action: "pause" } })

    // Mobile SessionView: single live mascot, explicit touch-friendly "回到事项" control & zero overflow
    await page.goto(`${base}/#/sessions/ses_2`)
    await page.locator('[data-session-muse-header]').waitFor()
    assert.equal(await page.locator('[data-muse-mascot="session"]').count(), 1)
    assert.equal(await page.locator('[data-transcript] [data-muse-mascot]').count(), 0)
    const mobileBack = page.locator('[data-session-back-item="ST-42"]')
    await mobileBack.waitFor()
    const mobileBackBox = await mobileBack.boundingBox()
    assert.ok(mobileBackBox && mobileBackBox.height >= 36 && mobileBackBox.width <= 390, `mobile back-to-item button should have generous touch target (${JSON.stringify(mobileBackBox)})`)
    await noOverflow(page, `session mobile ${theme}`)
    if (shots && theme === "light") { await settle(page); await page.screenshot({ path: `${shots}/session-mobile-light.png` }) }
    await mobileBack.click()
    await page.locator('[data-muse-stage="item"]').waitFor()
    await page.close()
  }

  assert.deepEqual(errors, [])
  console.log(JSON.stringify({
    passed: true,
    scenarios: [
      "desktop/mobile × light/dark",
      "Muse live stage & single-mascot SessionView",
      "confirmations cancel/Escape/confirm for pause/resume/drop/done/new_cycle",
      "closed-item explicit new-cycle composer (done/fail yes, drop/archived no)",
      "workflow/git/deps workbench + closable diff tab + ref attach",
      "virtualized worklog + Item <-> Session scroll restore",
    ],
  }))
} finally {
  await browser.close()
}
