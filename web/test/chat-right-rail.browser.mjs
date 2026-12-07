// Browser tests for UX v2 Phase 1 C2 (Chat right rail): Open/close/persist, Overview (SubSteps, Origin,
// Outputs + PR pill, ResizeObserver-adaptive Recent actions), Changes (sticky FileHead, unified diff,
// hunk folding "另有 N 处改动 +a −b", file jump, scroll fade), Today view (timeline + now line +
// clickable Steve done markers + tomorrow merge), responsive widths (1920/1512/1280/1120 overlay/390),
// and optional light/dark comparison screenshots when STEVE_TEST_SHOTS is set.
import assert from "node:assert/strict"
import { createServer } from "node:http"
import { mkdir } from "node:fs/promises"
import { NOTICE_READ_DWELL_MS } from "../src/notify-cursor.ts"
import { INITIAL_EAGER_DIFF_FILES } from "../src/thread/chat-right-model.ts"
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright")
const browser = await chromium.launch({
  headless: true,
  ...(process.env.PLAYWRIGHT_EXECUTABLE ? { executablePath: process.env.PLAYWRIGHT_EXECUTABLE } : {}),
})
const base = process.env.STEVE_TEST_WEB || "http://127.0.0.1:5197"
const shots = process.env.STEVE_TEST_SHOTS || ""
if (shots) await mkdir(shots, { recursive: true })

const TZ = "Asia/Shanghai"
const at = (dayOffset, h, m) => Date.UTC(2026, 11, 6 + dayOffset, h - 8, m, 0)
const NOW = at(0, 14, 20)
// Exceeds `MAX_VISIBLE_ACTIONS` (28) in `web/src/thread/chat-right-model.ts` so M4 always overflows
// and renders `[data-chat-right-actions-toggle]` regardless of OS font metrics or viewport height.
const M4_ACTION_COUNT = 32
const NOTICE_READ_DWELL_MARGIN_MS = 600 // headroom for browser timer jitter past NOTICE_READ_DWELL_MS
const NOTICE_READ_DWELL_WAIT_MS = NOTICE_READ_DWELL_MS + NOTICE_READ_DWELL_MARGIN_MS

const ws = { id: "ws_c2", name: "Acme Engineering", description: "", item_prefix: "ST", sort: 0, created: 0, role: "owner" }
const projects = [
  { id: "proj_ba", workspace_id: "ws_c2", name: "billing-api", description: "Payments", device_id: "dev_1", path: "/srv/billing-api", kind: "git", worktree: false, default_bot: null, release: null, archived: false, created: 0, updated: 0 },
  { id: "proj_oh", workspace_id: "ws_c2", name: "ops-handbook", description: "Runbooks", device_id: "dev_1", path: "/srv/ops-handbook", kind: "git", worktree: false, default_bot: null, release: null, archived: false, created: 0, updated: 0 },
]
const bots = [
  { id: "steve", name: "Steve", role: "Assistant", main: true, harness: "claude", model: "claude-opus-4", rules: "", persona: "", proactive: 1, accept_mode: "manual", perm_mode: "ask", avatar: {}, default_project: null, prompt: null, device: null, enabled: true, revision: 1, updated: 0, workspaces: ["ws_c2"] },
  { id: "bot_claude", name: "Claude Code", role: "Engineer", main: false, harness: "claude", model: "claude-opus-4", rules: "", persona: "", proactive: 1, accept_mode: "manual", perm_mode: "ask", avatar: {}, default_project: null, prompt: null, device: null, enabled: true, revision: 1, updated: 0, workspaces: ["ws_c2"] },
]

const baseDecisions = [
  { id: "dec_rate", ws: "ws_c2", kind: "ask", subject_type: "item", subject_id: "ST-201", item_id: "ST-201", session_id: null, question: { kind: "raw", text: "限流策略选按商户还是按来源 IP" }, draft: "", options: ["按商户", "按 IP"], status: "open", result: null, requested_by: "steve", created: NOW - 3 * 60_000, resolved: null, undo_until: null, space_id: null, tier: "decide", folded: null, revision: 1 },
]

const baseItems = [
  { id: "ST-201", ws: "ws_c2", no: 201, title: "退款接口限流方案", state: { kind: "active" }, cycle: 1, revision: 1, delivery_revision: 0, delivery: [], waits: ["decision"], op_blockers: [], priority: "medium", star: false, archived: false, design_gate: false, project_id: "proj_ba", bot_id: "steve", source: "chat", created: NOW - 40 * 60_000, updated: NOW - 3 * 60_000, goals: 1, tags: [], plan_done: 0, plan_total: 0, detail_stamp: 0, has_branch: false },
  { id: "ST-205", ws: "ws_c2", no: 205, title: "修复对账任务凌晨超时", state: { kind: "active" }, cycle: 1, revision: 1, delivery_revision: 0, delivery: [], waits: [], op_blockers: [], priority: "high", star: false, archived: false, design_gate: false, project_id: "proj_ba", bot_id: "bot_claude", source: "chat", created: NOW - 25 * 60_000, updated: NOW - 2 * 60_000, goals: 1, tags: [], plan_done: 3, plan_total: 5, detail_stamp: 0, has_branch: true },
  { id: "ST-207", ws: "ws_c2", no: 207, title: "Q4 OnCall 复盘要点", state: { kind: "active" }, cycle: 1, revision: 1, delivery_revision: 0, delivery: [], waits: [], op_blockers: [], priority: "medium", star: false, archived: false, design_gate: false, project_id: "proj_oh", bot_id: "steve", source: "chat", created: NOW - 15 * 60_000, updated: NOW - 6 * 60_000, goals: 1, tags: [], plan_done: 1, plan_total: 2, detail_stamp: 0, has_branch: false },
  { id: "ST-190", ws: "ws_c2", no: 190, title: "修复流水回调幂等键", state: { kind: "closed", outcome: "finished", by: "steve" }, cycle: 1, revision: 1, delivery_revision: 0, delivery: [], waits: [], op_blockers: [], priority: "medium", star: false, archived: false, design_gate: false, project_id: "proj_ba", bot_id: "bot_claude", source: "chat", created: at(0, 8, 20), updated: at(0, 10, 45), goals: 1, tags: [], plan_done: 2, plan_total: 2, detail_stamp: 0, has_branch: false },
  { id: "ST-191", ws: "ws_c2", no: 191, title: "更新值班故障升级路径", state: { kind: "closed", outcome: "finished", by: "steve" }, cycle: 1, revision: 1, delivery_revision: 0, delivery: [], waits: [], op_blockers: [], priority: "medium", star: false, archived: false, design_gate: false, project_id: "proj_oh", bot_id: "steve", source: "chat", created: at(0, 9, 10), updated: at(0, 12, 15), goals: 1, tags: [], plan_done: 2, plan_total: 2, detail_stamp: 0, has_branch: false },
]

const baseSessions = [
  { id: "sess_205", ws: "ws_c2", no: 12, item_id: "ST-205", bot_id: "bot_claude", harness: "claude", model: "claude-opus-4", cwd: "/srv/billing-api", title: "修复对账任务凌晨超时", status: "running", created: NOW - 20 * 60_000, updated: NOW - 2 * 60_000, readonly: false, busy: true, queued: 0 },
  { id: "sess_207", ws: "ws_c2", no: 13, item_id: "ST-207", bot_id: "steve", harness: "claude", model: "claude-opus-4", cwd: "/srv/ops-handbook", title: "Q4 OnCall 复盘要点", status: "running", created: NOW - 15 * 60_000, updated: NOW - 6 * 60_000, readonly: false, busy: true, queued: 0 },
]

const chatMessages = [
  { id: "m_origin_205", ws: "ws_c2", author: "me", text: "昨晚对账任务又超时了，把渠道流水改成并发拉取并发个修复 PR。", item_id: "ST-205", created: NOW - 25 * 60_000, meta: null },
  { id: "m_steve_205", ws: "ws_c2", author: "steve", text: "收到，已交给 Claude Code 拆并发拉取与退避重试。", item_id: "ST-205", created: NOW - 24 * 60_000, meta: null },
]

const baseEvents = [
  {
    id: "ev_standup",
    meeting_id: "m_1",
    calendar: { id: "cal_work", name: "Engineering", scope: "mine", color: "#3b82f6" },
    title: "核心交易线晨会",
    all_day: false,
    start_ms: at(0, 9, 30),
    end_ms: at(0, 10, 15),
    start: "2026-12-06 09:30",
    end: "2026-12-06 10:15",
    status: "confirmed",
    busy_only: false,
    location: "4F 玉兰",
    version: 1,
  },
  {
    id: "ev_arch",
    meeting_id: "m_2",
    calendar: { id: "cal_work", name: "Engineering", scope: "mine", color: "#10b981" },
    title: "Q4 架构扩展评审",
    all_day: false,
    start_ms: at(0, 14, 0),
    end_ms: at(0, 15, 0),
    start: "2026-12-06 14:00",
    end: "2026-12-06 15:00",
    status: "confirmed",
    busy_only: false,
    location: "Zoom",
    version: 1,
  },
  {
    id: "ev_billing",
    meeting_id: "m_3",
    calendar: { id: "cal_work", name: "Engineering", scope: "mine", color: "#8b5cf6" },
    title: "资金对账 SLA 对齐",
    all_day: false,
    start_ms: at(0, 16, 30),
    end_ms: at(0, 17, 30),
    start: "2026-12-06 16:30",
    end: "2026-12-06 17:30",
    status: "confirmed",
    busy_only: false,
    location: "4F 银杏",
    version: 1,
  },
  {
    id: "ev_tomorrow",
    meeting_id: "m_4",
    calendar: { id: "cal_work", name: "Engineering", scope: "mine", color: "#3b82f6" },
    title: "结算系统灰度评审",
    all_day: false,
    start_ms: at(1, 10, 30),
    end_ms: at(1, 11, 30),
    start: "2026-12-07 10:30",
    end: "2026-12-07 11:30",
    status: "confirmed",
    busy_only: false,
    location: "5F 会议室",
    version: 1,
  },
]

const baseTodos = [
  { id: "td_today", text: "看 OnCall 交接文档", state: "open", item_id: null, matter: null, due: at(0, 18, 0), due_quote: null, due_kind: "time", due_date: null, source: "you", writer: "u1", created: at(0, 8, 0), updated: at(0, 8, 0), closed: null, kind: "todo", parent: null, target_date: null, remind_at: null, snooze_until: null, block_event: null, pri: 1, star: false, recur: null, progress: null, sources: [], people: [] },
  { id: "td_tom", text: "确认对账窗口压测阈值", state: "open", item_id: null, matter: null, due: null, due_quote: null, due_kind: "date", due_date: "2026-12-07", source: "you", writer: "u1", created: at(0, 9, 0), updated: at(0, 9, 0), closed: null, kind: "todo", parent: null, target_date: null, remind_at: null, snooze_until: null, block_event: null, pri: 2, star: true, recur: null, progress: null, sources: [], people: [] },
]

const patchReconcile = [
  "diff --git a/src/worker/reconcile.rs b/src/worker/reconcile.rs",
  "index a1b2c3d..d4e5f6a 100644",
  "--- a/src/worker/reconcile.rs",
  "+++ b/src/worker/reconcile.rs",
  "@@ -18,6 +18,9 @@ const PAGE_LIMIT: usize = 200;",
  "+const MAX_CONCURRENCY: usize = 6;",
  "+const BACKOFF_BASE_MS: u64 = 150;",
  "+const BACKOFF_MAX_MS: u64 = 2_400;",
  " pub async fn sync_ledger(job: &LedgerJob) -> Result<Summary> {",
  "-    let mut pages = fetch_pages_serial(job).await?;",
  "+    let mut pages = fetch_pages_concurrent(job, MAX_CONCURRENCY).await?;",
  "     merge_entries(pages)",
  " }",
  "@@ -64,5 +67,8 @@ async fn fetch_page(client: &Http, cursor: &str) -> Result<Page> {",
  "-    client.get_page(cursor).await",
  "+    with_retry(BACKOFF_BASE_MS, BACKOFF_MAX_MS, || {",
  "+        client.get_page(cursor)",
  "+    }).await",
  " }",
  "@@ -112,4 +118,5 @@ pub fn summarize_job(job: &LedgerJob) -> Summary {",
  "     let mut total = 0;",
  "-    total += job.legacy_counter;",
  "+    total += job.processed_pages;",
  "+    metrics::record_pages(total);",
  "     Summary { total }",
  " }",
].join("\n")

const patchTest = [
  "diff --git a/src/worker/reconcile_test.rs b/src/worker/reconcile_test.rs",
  "index 9998887..1112223 100644",
  "--- a/src/worker/reconcile_test.rs",
  "+++ b/src/worker/reconcile_test.rs",
  "@@ -42,6 +42,15 @@ async fn handles_rate_limit_retry() {",
  "+    let server = mock_rate_limit(2).await;",
  "+    let ledger = server.ledger_client();",
  "+    let res = sync_ledger(&server.job()).await.unwrap();",
  "+    assert_eq!(res.total, 6);",
  "+    assert!(server.attempts() >= 3);",
  " }",
  "+#[tokio::test]",
  "+async fn bounded_concurrency_caps_inflight() {",
  "+    let res = sync_ledger(&mock_slow_pages(12).job()).await.unwrap();",
  "+    assert!(res.peak_inflight <= 6);",
  "+}",
].join("\n")

const patchLimits = [
  "diff --git a/src/config/limits.rs b/src/config/limits.rs",
  "index 2223334..5556667 100644",
  "--- a/src/config/limits.rs",
  "+++ b/src/config/limits.rs",
  "@@ -10,6 +10,12 @@ pub struct LedgerConfig {",
  "     pub page_limit: usize,",
  "-    pub timeout_secs: u64,",
  "+    pub max_concurrency: usize,",
  "+    pub backoff_base_ms: u64,",
  "+    pub backoff_max_ms: u64,",
  "+    pub max_retries: u32,",
  "+    pub jitter_ratio: f32,",
  "+    pub timeout_secs: u64,",
  " }",
].join("\n")

function buildTranscriptEvents(count = 16) {
  const specs = [
    ["Read", "read", "src/worker/reconcile.rs"],
    ["Search", "search", "fetch_pages_serial"],
    ["Read", "read", "src/worker/retry.rs"],
    ["Edit", "edit", "src/worker/reconcile.rs", 28, 6],
    ["Edit", "edit", "src/worker/reconcile_test.rs", 18, 2],
    ["Bash", "exec", "cargo test -p billing-worker -- reconcile"],
    ["Read", "read", "src/config/limits.rs"],
    ["Search", "search", "LEDGER_TIMEOUT_SECS"],
    ["Edit", "edit", "src/config/limits.rs", 6, 2],
    ["Bash", "exec", "cargo test -p billing-worker -- backoff"],
    ["Read", "read", "src/metrics/ledger.rs"],
    ["Edit", "edit", "src/metrics/ledger.rs", 14, 1],
    ["Bash", "exec", "cargo clippy -p billing-worker"],
    ["Read", "read", "docs/reconcile-bench.md"],
    ["Edit", "edit", "docs/reconcile-bench.md", 20, 5],
    ["Bash", "exec", "cargo test --workspace --no-fail-fast"],
  ]
  const extraTemplates = [
    ["Read", "read"],
    ["Search", "search"],
    ["Edit", "edit"],
    ["Bash", "exec"],
  ]
  const selectedSpecs = [...specs]
  for (let i = specs.length; i < count; i += 1) {
    const [name, category] = extraTemplates[i % extraTemplates.length]
    const target =
      category === "exec"
        ? `cargo test -p billing-worker -- shard_${i + 1}`
        : category === "search"
          ? `reconcile_symbol_${i + 1}`
          : `src/worker/extra_${i + 1}.rs`
    selectedSpecs.push(category === "edit" ? [name, category, target, 4, 1] : [name, category, target])
  }
  const activeSpecs = selectedSpecs.slice(0, count)
  const events = [{ seq: 1, kind: "user", ts: NOW - (activeSpecs.length + 6) * 60_000, data: { text: "修并发拉取与重试", via: "me" } }]
  activeSpecs.forEach(([name, category, target, add, rem], idx) => {
    const isLast = idx === activeSpecs.length - 1
    events.push({
      seq: idx + 2,
      kind: "tool",
      ts: NOW - (activeSpecs.length + 2 - idx) * 60_000,
      data: {
        tool: {
          id: `tool_${idx + 1}`,
          origin: "harness",
          name,
          category,
          title: `${name} ${target}`,
          target,
          phase: isLast ? "running" : "succeeded",
          ...(add != null ? { result: [{ type: "diff", path: target, added: add, removed: rem }] } : {}),
          action: category === "exec" ? { type: "exec", command: target } : { type: "tool", args: { path: target } },
        },
      },
    })
  })
  return events
}

async function mountFixture(page, { theme = "light", railPref = "unset", initScript = null } = {}) {
  const todos = baseTodos.map((x) => ({ ...x }))
  await page.addInitScript(({ theme, railPref }) => {
    localStorage.setItem("steve-lang", "zh-CN")
    localStorage.setItem("steve-onboarded", "1")
    localStorage.setItem("steve-theme", theme)
    if (railPref === "unset") localStorage.removeItem("steve-chat-rail")
    else localStorage.setItem("steve-chat-rail", railPref)
  }, { theme, railPref })
  if (initScript) await page.addInitScript(initScript)

  await page.route((u) => u.pathname === "/auth/hello" || u.pathname.startsWith("/api/"), async (route) => {
    const req = route.request()
    const path = new URL(req.url()).pathname
    const u = new URL(req.url())
    const json = (v, status = 200) =>
      route.fulfill({ status, contentType: "application/json", body: JSON.stringify(v) }).catch(() => {})

    if (path === "/auth/hello") return json({ name: "steve", api: 2, version: "0.4.12", login: { token: false, oidc: false } })
    if (path === "/api/shell") {
      return json({
        version: "0.4.12",
        web_version: "0.4.12",
        owner: true,
        update: null,
        workspace: ws,
        workspaces: [ws],
        bots,
        allBots: bots.map((b) => ({ id: b.id, name: b.name, workspaces: ["ws_c2"] })),
        projects,
        tags: [],
        tagUses: {},
        settings: { theme, onboard: "done" },
        devices: [],
        runtimes: [],
        notifications: [],
        notifySeen: 0,
      })
    }
    if (path === "/api/snapshot") {
      return json({
        epoch: "ep1",
        rev: 1,
        cursor: "1",
        views: {
          decision: baseDecisions,
          item: baseItems,
          session: baseSessions,
          message: { views: chatMessages, next: null, rev: 1 },
        },
      })
    }
    if (path === "/api/views") return json({ rev: 1, views: [], missing: [] })
    if (path === "/api/stream") return
    if (path === "/api/me") return json({ user: { id: "u1", name: "Alex Lin", email: "alex@example.test", role: "owner" }, version: "0.4.12", web_version: "0.4.12" })
    if (path === "/api/people/me/avatar") return route.fulfill({ status: 404, body: "" }).catch(() => {})
    if (path === "/api/plugins/themes") return json({ themes: [] })
    if (path === "/api/summary") return json({ ws: "ws_c2", workspace_name: ws.name, thinking: false, hold: null })
    if (path === "/api/notifications") return json([])
    if (path === "/api/conversations/channels") return json({ channels: [] })
    if (path === "/api/conversations") return json({ conversations: [], has_more: false, next_offset: null, total: 0 })
    if (path === "/api/calendar/sources") return json([])
    if (path === "/api/calendar/events") {
      return json({
        range: { from: "2026-12-06", to: "2026-12-07", tz: TZ, from_ms: at(0, 0, 0), to_ms: at(2, 0, 0) },
        events: baseEvents,
        calendars: [{ id: "cal_work", name: "Engineering", scope: "mine", color: "#3b82f6", state: "ok", as_of: null, error: null }],
      })
    }
    if (path === "/api/digest/bot") return json({ schedule_id: "sched_digest", digest_state: { state: "running" } })
    if (path === "/api/me/attention/since") {
      return json({
        seen_at: NOW,
        now: NOW,
        away_ms: 0,
        show: false,
        done_count: 0,
        new_todos_count: 0,
        inferred_todos_count: 0,
        new_decisions_count: 0,
      })
    }
    if (path === "/api/me/attention/seen" && req.method() === "PUT") return json({ seen_at: NOW })
    if (path === "/api/digest/todos" && req.method() === "GET") return json({ todos })
    if (path.startsWith("/api/digest/todos/") && req.method() === "POST") {
      const id = path.split("/").pop()
      const body = req.postDataJSON()
      const found = todos.find((x) => x.id === id)
      if (found) {
        found.state = body.state
        found.closed = body.state === "done" ? NOW : null
        found.updated = NOW
      }
      return json({ ok: true, change: `chg_${id}`, next: null })
    }
    if (path === "/api/settings/models") {
      return json({
        steve: { bot_id: "steve", name: "Steve", harness: "claude", model: "claude-opus-4", bot_effort: null, runs_on: "claude", models: ["claude-opus-4"], effort: null, note: null, model_note: null },
        harnesses: [],
        max: 3,
        purposes: [],
        agents: [],
      })
    }
    if (path === "/api/items/ST-205") {
      return json({
        id: "ST-205",
        source: ["chat", "chat"],
        cwd: "/srv/billing-api",
        branch: "feat/concurrent-ledger-fetch",
        plan: [
          { step: "拆出渠道分页游标接口", done: true },
          { step: "接入有限并发池与指数退避重试", done: true },
          { step: "补充并发重试单元与限流测试", done: true },
          { step: "验证全量对账指标上报", done: false },
          { step: "推送分支并通过 CI 检查", done: false },
        ],
        goalsList: [{ version: 1, text: "修复对账任务凌晨超时", created: NOW - 25 * 60_000 }],
        planRounds: [],
        timeline: [{ id: 1, ts: NOW - 24 * 60_000, actor: "steve", kind: "progress", text: "并发重构压测中", session_id: "sess_205" }],
        artifacts: [
          { id: "art_pr_218", kind: "pr", title: "PR #218 · 并发拉取对账流水", location: "https://github.com/acme/billing-api/pull/218", created: NOW - 4 * 60_000, delivery_id: null },
          { id: "art_bench", kind: "report", title: "压测对比报告.md", location: "docs/reconcile-bench.md", created: NOW - 3 * 60_000, delivery_id: null },
        ],
        decisions: [
          {
            id: "dec_rel_205",
            ws: "ws_c2",
            kind: "approve",
            subject_type: "release",
            subject_id: "rel_205",
            item_id: "ST-205",
            session_id: null,
            question: { kind: "raw", text: "发布合并 PR #218" },
            draft: "",
            options: ["approve"],
            status: "resolved",
            result: { approved: true, outcome: "released", kind: "hub" },
            requested_by: "bot_claude",
            created: NOW - 4 * 60_000,
            resolved: NOW - 3 * 60_000,
            undo_until: null,
            space_id: null,
            tier: "decide",
            folded: null,
            revision: 2,
          },
        ],
        dependents: [],
        annotations: [],
        thread: { follow: true, origin_msg: "m_origin_205" },
      })
    }
    if (path === "/api/items/ST-205/git") {
      return json({
        status: "ready",
        branch: "feat/concurrent-ledger-fetch",
        base: "origin/main",
        worktree: "/srv/billing-api",
        head: "deadbeef205",
        dirty: true,
        dirty_files: 3,
        merged: false,
        commits: [],
        total_commits: 2,
        omitted_commits: 0,
        files: [
          { path: "src/worker/reconcile.rs", status: "modified", added: 8, removed: 3, binary: false },
          { path: "src/worker/reconcile_test.rs", status: "modified", added: 9, removed: 0, binary: false },
          { path: "src/config/limits.rs", status: "modified", added: 6, removed: 1, binary: false },
        ],
        total_files: 3,
        omitted_files: 0,
        total_added: 23,
        total_removed: 4,
        truncated: false,
      })
    }
    if (path === "/api/items/ST-205/git/diff") {
      const fp = u.searchParams.get("path")
      return json({
        status: "ready",
        path: fp,
        old_path: null,
        added: fp === "src/worker/reconcile.rs" ? 8 : fp === "src/config/limits.rs" ? 6 : 9,
        removed: fp === "src/worker/reconcile.rs" ? 3 : fp === "src/config/limits.rs" ? 1 : 0,
        binary: false,
        truncated: false,
        patch: fp === "src/worker/reconcile.rs" ? patchReconcile : fp === "src/config/limits.rs" ? patchLimits : patchTest,
      })
    }
    if (/^\/api\/items\/(ST-190|ST-191|ST-201|ST-207)$/.test(path)) {
      const id = path.split("/").pop()
      const item = baseItems.find((i) => i.id === id)
      return json({
        id,
        source: ["chat", "chat"],
        cwd: "/srv/billing-api",
        branch: null,
        plan: [{ step: "确认边界条件", done: true }, { step: "完成验证", done: item.state.kind === "closed" }],
        goalsList: [{ version: 1, text: item.title, created: item.created }],
        planRounds: [],
        timeline: [{ id: 1, ts: item.updated, actor: "steve", kind: "sys", text: item.title, session_id: null }],
        artifacts: [],
        decisions: [],
        dependents: [],
        annotations: [],
        thread: null,
      })
    }
    if (/^\/api\/items\/[^/]+\/git$/.test(path)) {
      return json({ status: "no_branch", branch: null, base: null, worktree: null, head: null, dirty: false, dirty_files: 0, merged: false, commits: [], total_commits: 0, omitted_commits: 0, files: [], total_files: 0, omitted_files: 0, total_added: 0, total_removed: 0, truncated: false })
    }
    if (path === "/api/sessions/sess_205/events") return json({ events: buildTranscriptEvents(), next: null })
    if (/^\/api\/sessions\/[^/]+\/events$/.test(path)) return json({ events: [], next: null })
    if (/^\/api\/sessions\/[^/]+\/queued$/.test(path)) return json([])
    return route.fulfill({ status: 404, json: {} }).catch(() => {})
  })
}

const errors = []
const noHorizontalOverflow = async (page, label) => {
  const ok = await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth + 1)
  assert.equal(ok, true, `${label}: horizontal overflow`)
}

try {
  /* ── 1. Desktop Light: 1512 (Today, Overview, Changes), 1920, 1280, reload/TTL, and 1120 overlay ── */
  {
    const ctx = await browser.newContext({
      viewport: { width: 1512, height: 982 },
      colorScheme: "light",
      reducedMotion: "reduce",
      locale: "zh-CN",
      timezoneId: TZ,
    })
    const page = await ctx.newPage()
    page.setDefaultTimeout(10_000)
    await page.clock.setFixedTime(NOW)
    page.on("pageerror", (e) => errors.push(`desktop-light: ${e.message}`))
    await mountFixture(page, { theme: "light", railPref: "unset" })

    await page.goto(`${base}/#/`)
    await page.locator('[data-chat-right-panel="today"]').waitFor()
    const headerGeo1512 = await page.evaluate(() => {
      const h = document.querySelector("[data-chat-header]")?.getBoundingClientRect()
      const dot = document.querySelector("[data-hero-status-dot]")
      const label = document.querySelector("[data-hero-label]")?.textContent?.trim() ?? ""
      return { h: h?.height ?? 0, hasDot: Boolean(dot), state: dot?.getAttribute("data-hero-state") ?? "", label }
    })
    assert.ok(headerGeo1512.h > 0 && headerGeo1512.h <= 54, `desktop header must stay compact single row, got ${headerGeo1512.h}`)
    assert.equal(headerGeo1512.hasDot, true, "hero avatar must render semantic status dot")
    assert.equal(headerGeo1512.state, "idle", `expected idle hero state on quiet home, got ${headerGeo1512.state}`)
    assert.ok(headerGeo1512.label.length > 0, "accessible hero status label must remain populated")
    assert.equal(await page.locator('[data-chat-right-now-line]').count(), 0, "hourly grid now-line must be removed")
    assert.equal(await page.locator('[data-chat-right-now-bar]').count(), 0, "hourly grid now-bar must be removed")
    assert.equal(await page.locator('[data-chat-right-today-event="ev_standup"]').count(), 0, "ended morning meeting must be omitted from Right.Upcoming")
    await page.locator('[data-chat-right-upcoming] [data-chat-right-today-event="ev_arch"]').waitFor()
    await page.locator('[data-chat-right-upcoming] [data-chat-right-today-todo="td_today"]').waitFor()
    assert.equal((await page.locator('[data-nav-count="items"]').innerText()).trim(), "2", "sidebar items badge matches running + idle")
    assert.equal((await page.locator('[data-rail-toggle]').innerText()).trim(), "", "right rail toggle must be icon-only")
    assert.equal(await page.locator('[data-rail-toggle]').getAttribute("aria-label"), "今天 / 打开的那件事", "right rail toggle aria-label must describe Today / Open item")
    await page.locator('[data-rail-toggle]').hover()
    await page.locator('[role="tooltip"]').waitFor()
    assert.ok((await page.locator('[role="tooltip"]').innerText()).includes("今天 / 打开的那件事"), "hover tooltip must say 今天 / 打开的那件事")
    await page.mouse.move(0, 0)
    const headText1512 = (await page.locator('[data-rail-head]').innerText()).trim()
    assert.ok(headText1512.includes("今天"), `expected 今天 in rail header, got: ${headText1512}`)
    assert.equal(/场会议|项已办|份报告/.test(headText1512), false, `Today header must omit manual counts, got: ${headText1512}`)
    await page.locator('[data-chat-right-open-calendar]').waitFor()
    const tomorrowText = (await page.locator('[data-chat-right-tomorrow]').innerText()).trim()
    assert.ok(tomorrowText.includes("明天 2 项"), `tomorrow footer must show count only, got: ${tomorrowText}`)
    assert.equal(await page.locator('[data-chat-right-tomorrow-entry]').count(), 0, "tomorrow footer must never list individual rows")
    await page.evaluate(() => document.fonts.ready)

    // Verify 30vw width at 1512 (~454px) & checklist meeting styling
    const asideWidth1512 = await page.locator('[data-rail="aside"]').evaluate((el) => el.getBoundingClientRect().width)
    assert.ok(asideWidth1512 >= 445 && asideWidth1512 <= 462, `expected ~454px at 1512, got ${asideWidth1512}`)
    await noHorizontalOverflow(page, "1512-today-light")
    if (shots) await page.screenshot({ path: `${shots}/1512-today-light.png` })

    // Expanding left-rail 今天完成 (collapsed by default inside left scroll column): done rows show ✓ 事项完成 and stay out of Today
    const todayPanelText492 = await page.locator('[data-chat-right-panel="today"]').innerText()
    assert.equal(await page.locator('[data-chat-todos-done-list]').count(), 0, "Done today must start collapsed by default")
    await page.locator('[data-chat-todos-done-toggle]').click()
    await page.locator('[data-chat-todo-row="done:item:ST-190"]').waitFor()
    assert.ok((await page.locator('[data-chat-todo-row="done:item:ST-190"]').innerText()).includes("✓ 事项完成"))
    const leftDoneTitles = await page.locator('[data-chat-todos-done-list] [data-chat-todo-row] a').allInnerTexts()
    assert.ok(leftDoneTitles.length > 0, "expected completed titles in left rail")
    for (const title of leftDoneTitles) {
      assert.equal(todayPanelText492.includes(title.trim()), false, `done title ${title} must not appear in Today right panel`)
    }
    await page.locator('[data-chat-todo-row="done:item:ST-190"] a').click()
    await page.locator('[data-chat-right-panel="overview"]').waitFor()
    await page.locator('[data-chat-right-back-today]').waitFor()
    assert.ok(page.url().endsWith("/#/"), "clicking done row must stay on chat")

    // Clicking top "Today" back button immediately returns to Today checklist
    await page.locator('[data-chat-right-back-today]').click()
    await page.locator('[data-chat-right-panel="today"]').waitFor()

    // Ticking a due-today todo in Today moves it immediately into Done today with ✓ 你 & undo
    await page.locator('[data-chat-right-todo-complete="td_today"]').click()
    await page.locator('[data-chat-right-upcoming] [data-chat-right-today-todo="td_today"]').waitFor({ state: "detached" })
    await page.waitForFunction(() => document.querySelector('[data-chat-todos-done-count]')?.textContent?.trim() === "3")
    await page.locator('[data-chat-todo-row="done:todo:td_today"]').waitFor()
    assert.ok((await page.locator('[data-chat-todo-row="done:todo:td_today"]').innerText()).includes("✓ 你"))
    await page.locator('[data-chat-todo-undo="td_today"]').waitFor()

    // Expand collapsed Running group and click ST-205 to open Overview (SubSteps, Origin, PR, Adaptive actions)
    await page.locator('[data-chat-todos-group-toggle="running"]').click()
    await page.locator('[data-chat-todo-row="item:ST-205"]').click()
    await page.locator('[data-chat-right-pr="art_pr_218"]').waitFor()
    await page.locator('[data-chat-right-branch]').waitFor()
    assert.equal((await page.locator('[data-chat-right-branch]').innerText()).trim(), "feat/concurrent-ledger-fetch")
    await page.locator('[data-chat-right-open-changes]').waitFor()
    await page.locator('[data-chat-right-section="progress"] [data-plan]').waitFor()
    await page.locator('[data-chat-right-actions-total="16"]').waitFor()
    const originMetaText = (await page.locator('[data-chat-right-origin-meta]').innerText()).trim()
    assert.ok(originMetaText.includes("你") && /\d{2}:\d{2}/.test(originMetaText), `expected sender + time in Origin meta, got ${originMetaText}`)
    const originText = await page.locator('[data-chat-right-section="origin"]').innerText()
    assert.ok(originText.includes("渠道流水"), "Origin should show linked thread origin_msg")
    await page.locator('[data-chat-right-pr="art_pr_218"] button').focus()
    await page.keyboard.press("Tab")
    assert.equal(await page.evaluate(() => document.activeElement?.hasAttribute("data-chat-right-open-changes")), true, "Tab moves focus onto open-changes button")
    const changesFocusRing = await page.locator('[data-chat-right-open-changes]').evaluate((el) => getComputedStyle(el).boxShadow)
    assert.notEqual(changesFocusRing, "none", "open-changes button shows visible focus ring on keyboard Tab")
    await page.evaluate(() => document.activeElement?.blur?.())
    await page.waitForFunction(() => {
      const c = Number(document.querySelector('[data-chat-right-actions-count]')?.getAttribute("data-chat-right-actions-count") ?? 99)
      return c >= 2 && c < 16
    })
    const count1512 = Number(await page.locator('[data-chat-right-actions-count]').getAttribute("data-chat-right-actions-count"))
    assert.ok(count1512 >= 2 && count1512 < 16, `1512 should show bounded whole action rows, got ${count1512}`)
    // Verify no action row is clipped vertically
    const clipped1512 = await page.evaluate(() => {
      const box = document.querySelector('[data-chat-right-panel="overview"]')
      const br = box.getBoundingClientRect()
      return [...box.querySelectorAll('[data-chat-right-action-item]')].some((el) => el.getBoundingClientRect().bottom > br.bottom + 1)
    })
    assert.equal(clipped1512, false, "recent actions must fit without bottom clipping")
    if (shots) await page.screenshot({ path: `${shots}/1512-overview-light.png` })

    // 1920x1080 shows more whole recent actions and <= 600px width
    await page.setViewportSize({ width: 1920, height: 1080 })
    await page.waitForFunction((prev) => Number(document.querySelector('[data-chat-right-actions-count]')?.getAttribute("data-chat-right-actions-count") ?? 0) > prev, count1512)
    const asideWidth1920 = await page.locator('[data-rail="aside"]').evaluate((el) => el.getBoundingClientRect().width)
    assert.ok(asideWidth1920 >= 565 && asideWidth1920 <= 600, `expected <= 600 (~576px) at 1920, got ${asideWidth1920}`)
    if (shots) await page.screenshot({ path: `${shots}/1920-overview-light.png` })

    // 1280x800 width check (~384px)
    await page.setViewportSize({ width: 1280, height: 800 })
    const asideWidth1280 = await page.locator('[data-rail="aside"]').evaluate((el) => el.getBoundingClientRect().width)
    assert.ok(asideWidth1280 >= 376 && asideWidth1280 <= 394, `expected ~384px at 1280, got ${asideWidth1280}`)
    await noHorizontalOverflow(page, "1280-overview-light")
    if (shots) await page.screenshot({ path: `${shots}/1280-overview-light.png` })

    // Back to 1512, switch to Changes tab (and capture 1280/1920 changes too when STEVE_TEST_SHOTS is set)
    await page.setViewportSize({ width: 1512, height: 982 })
    await page.locator('[data-chat-right-open-changes]').click()
    await page.locator('[data-chat-right-panel="changes"]').waitFor()
    await page.locator('[data-chat-right-diff-filehead="src/worker/reconcile.rs"]').waitFor()
    await page.waitForFunction(() => document.querySelector('[data-chat-right-panel="changes"]')?.textContent?.includes("jitter_ratio"))
    const foldText = await page.locator('[data-chat-right-hunk-fold="src/worker/reconcile.rs"]').innerText()
    assert.ok(foldText.includes("另有 2 处改动") && foldText.includes("\u2212"), `unexpected fold bar: ${foldText}`)
    await page.waitForFunction(() => !!document.querySelector('[data-chat-right-panel="changes"]')?.getAttribute("data-more"))
    const changesMore = await page.locator('[data-chat-right-panel="changes"]').getAttribute("data-more")
    assert.ok(changesMore && changesMore.length > 0, "changes pane should show bottom scroll fade")
    if (shots) {
      await page.screenshot({ path: `${shots}/1512-changes-light.png` })
      await page.setViewportSize({ width: 1280, height: 800 })
      await page.screenshot({ path: `${shots}/1280-changes-light.png` })
      await page.setViewportSize({ width: 1920, height: 1080 })
      await page.screenshot({ path: `${shots}/1920-changes-light.png` })
      await page.setViewportSize({ width: 1512, height: 982 })
    }

    // Expand folded hunks + test file jump
    await page.locator('[data-chat-right-hunk-fold="src/worker/reconcile.rs"]').click()
    await page.locator('[data-chat-right-hunk-expanded="src/worker/reconcile.rs"]').waitFor()
    await page.locator('[data-chat-right-file-jump="src/config/limits.rs"]').click()

    // Reload keeps ST-205 + Changes tab in sessionStorage; expired TTL clears back to Today
    await page.reload()
    await page.locator('[data-chat-right-panel="changes"]').waitFor()
    await page.evaluate(() => {
      const k = "steve-chat-right-selection:ws_c2"
      const cur = JSON.parse(sessionStorage.getItem(k))
      sessionStorage.setItem(k, JSON.stringify({ ...cur, savedAt: Date.now() - 5 * 60 * 60 * 1000 }))
    })
    await page.reload()
    await page.locator('[data-chat-right-panel="today"]').waitFor()

    // × clears open item back to Today; × on Today collapses rail; ↗ navigates to detail
    await page.locator('[data-chat-todos-group-toggle="running"]').click()
    await page.locator('[data-chat-todo-row="item:ST-205"]').click()
    await page.locator('[data-chat-right-panel="overview"]').waitFor()
    await page.locator('[data-chat-right-clear]').click()
    await page.locator('[data-chat-right-panel="today"]').waitFor()
    if (shots) {
      await page.setViewportSize({ width: 1280, height: 800 })
      await page.screenshot({ path: `${shots}/1280-today-light.png` })
      await page.setViewportSize({ width: 1920, height: 1080 })
      await page.screenshot({ path: `${shots}/1920-today-light.png` })
      await page.setViewportSize({ width: 1512, height: 982 })
    }
    await page.locator('[data-rail-close]').click()
    await page.waitForFunction(() => !document.querySelector('[data-side-panel]'))
    await page.locator('[data-chat-todo-row="item:ST-205"]').click()
    await page.locator('[data-chat-right-panel="overview"]').waitFor()
    await page.locator('[data-chat-right-open-detail]').click()
    await page.waitForURL("**/#/items/ST-205")

    // 1024-1279px defaults closed when unset and opens as overlay without crushing center
    await page.setViewportSize({ width: 1120, height: 800 })
    await page.evaluate(() => {
      localStorage.removeItem("steve-chat-rail")
      sessionStorage.removeItem("steve-chat-right-selection:ws_c2")
    })
    await page.goto(`${base}/#/`)
    await page.reload()
    await page.locator('[data-chat-todos]').waitFor()
    assert.equal(await page.locator('[data-rail="aside"]').count(), 0, "1120px rail defaults closed")
    const centerWidthClosed = await page.locator('[data-chat-scroll]').evaluate((el) => el.getBoundingClientRect().width)
    await page.locator('[data-chat-todos-group-toggle="running"]').click()
    await page.locator('[data-chat-todo-row="item:ST-205"]').click()
    await page.locator('[data-rail-overlay="true"]').waitFor()
    const centerWidthOpen = await page.locator('[data-chat-scroll]').evaluate((el) => el.getBoundingClientRect().width)
    assert.ok(Math.abs(centerWidthClosed - centerWidthOpen) <= 1, "overlay right rail must not shrink center")
    if (shots) await page.screenshot({ path: `${shots}/1120-overlay-light.png` })
    await page.keyboard.press("Escape")
    await page.locator('[data-rail-overlay="true"]').waitFor({ state: "detached" })
    await ctx.close()
  }

  /* ── 2. Dark 1512x982 Screenshots & Render Verification ── */
  {
    const ctx = await browser.newContext({
      viewport: { width: 1512, height: 982 },
      colorScheme: "dark",
      reducedMotion: "reduce",
      locale: "zh-CN",
      timezoneId: TZ,
    })
    const page = await ctx.newPage()
    page.setDefaultTimeout(10_000)
    await page.clock.setFixedTime(NOW)
    page.on("pageerror", (e) => errors.push(`desktop-dark: ${e.message}`))
    await mountFixture(page, { theme: "dark", railPref: "unset" })
    await page.goto(`${base}/#/`)
    await page.locator('[data-chat-right-panel="today"]').waitFor()
    await page.evaluate(() => document.fonts.ready)
    if (shots) await page.screenshot({ path: `${shots}/1512-today-dark.png` })

    await page.locator('[data-chat-todos-group-toggle="running"]').click()
    await page.locator('[data-chat-todo-row="item:ST-205"]').click()
    await page.locator('[data-chat-right-panel="overview"]').waitFor()
    await page.locator('[data-chat-right-pr="art_pr_218"]').waitFor()
    if (shots) await page.screenshot({ path: `${shots}/1512-overview-dark.png` })

    await page.locator('[data-chat-right-open-changes]').click()
    await page.locator('[data-chat-right-panel="changes"]').waitFor()
    await page.locator('[data-chat-right-diff-filehead="src/worker/reconcile.rs"]').waitFor()
    await page.waitForFunction(() => document.querySelector('[data-chat-right-panel="changes"]')?.textContent?.includes("jitter_ratio"))
    if (shots) await page.screenshot({ path: `${shots}/1512-changes-dark.png` })
    await ctx.close()
  }

  /* ── 3. Mobile 390x844 Preserved (< 1024px) ── */
  {
    const ctx = await browser.newContext({
      viewport: { width: 390, height: 844 },
      colorScheme: "light",
      reducedMotion: "reduce",
      locale: "zh-CN",
      timezoneId: TZ,
    })
    const page = await ctx.newPage()
    page.setDefaultTimeout(10_000)
    await page.clock.setFixedTime(NOW)
    page.on("pageerror", (e) => errors.push(`mobile-390: ${e.message}`))
    await mountFixture(page, { theme: "light", railPref: "unset" })
    await page.goto(`${base}/#/`)
    await page.locator('[data-rail-toggle]').waitFor()
    await page.evaluate(() => document.fonts.ready)
    assert.equal(await page.locator('[data-rail="aside"]').count(), 0)
    await noHorizontalOverflow(page, "390-light")
    if (shots) await page.screenshot({ path: `${shots}/390-light.png` })
    await page.locator('[data-rail-toggle]').click()
    await page.locator('[data-rail="sheet"]').waitFor()
    await ctx.close()
  }

  /* ── 4. Blocked / quota-failing sessionStorage keeps right rail selection until 4h TTL expires ── */
  for (const [label, initScript] of [
    [
      "blocked-sessionStorage",
      () => {
        Object.defineProperty(window, "sessionStorage", {
          configurable: true,
          get() {
            throw new DOMException("blocked", "SecurityError")
          },
        })
      },
    ],
    [
      "quota-setItem",
      () => {
        const ss = window.sessionStorage
        const origSetItem = Storage.prototype.setItem
        Storage.prototype.setItem = function (key, value) {
          if (this === ss) throw new DOMException("quota exceeded", "QuotaExceededError")
          return origSetItem.call(this, key, value)
        }
      },
    ],
  ]) {
    const ctx = await browser.newContext({
      viewport: { width: 1512, height: 982 },
      colorScheme: "light",
      reducedMotion: "reduce",
      locale: "zh-CN",
      timezoneId: TZ,
    })
    try {
      const page = await ctx.newPage()
      page.setDefaultTimeout(10_000)
      await page.clock.setFixedTime(NOW)
      page.on("pageerror", (e) => errors.push(`${label}: ${e.message}`))
      await mountFixture(page, { theme: "light", railPref: "unset", initScript })
      await page.goto(`${base}/#/`)
      await page.locator('[data-chat-right-panel="today"]').waitFor()
      await page.locator('[data-chat-todos-group-toggle="running"]').click()
      await page.locator('[data-chat-todo-row="item:ST-205"]').click()
      await page.locator('[data-chat-right-panel="overview"]').waitFor()
      await page.locator('[data-chat-right-pr="art_pr_218"]').waitFor()

      await page.clock.setFixedTime(NOW + 60_000)
      await page.evaluate(() => document.dispatchEvent(new Event("visibilitychange")))
      await page.waitForTimeout(200)
      assert.equal(await page.locator('[data-chat-right-panel="overview"]').count(), 1, `${label}: selection stays on +1m visibilitychange`)
      assert.equal(await page.locator('[data-chat-right-panel="today"]').count(), 0, `${label}: must not reset to Today on +1m visibilitychange`)

      await page.clock.setFixedTime(NOW + 4 * 60 * 60 * 1000 + 60_000)
      await page.evaluate(() => document.dispatchEvent(new Event("visibilitychange")))
      await page.locator('[data-chat-right-panel="today"]').waitFor({ timeout: 2000 })
      assert.equal(await page.locator('[data-chat-right-panel="overview"]').count(), 0, `${label}: clears overview after 4h TTL expires`)
    } finally {
      await ctx.close()
    }
  }

  /* ── 5. Review Regressions (M1–M7) ── */
  {
    const sseClients = new Set()
    const sseServer = createServer((req, res) => {
      res.writeHead(200, { "content-type": "text/event-stream", "cache-control": "no-cache" })
      res.write(": keepalive\n\n")
      sseClients.add(res)
      req.on("close", () => sseClients.delete(res))
    })
    await new Promise((r) => sseServer.listen(0, "127.0.0.1", r))
    const ssePort = sseServer.address().port
    let sseRev = 10
    const sendSse = (obj) => {
      const payload = JSON.stringify(obj)
      for (const res of sseClients) res.write(`id: ep1:${++sseRev}\ndata: ${payload}\n\n`)
    }

    const mountReg = async (page) => {
      const calls = []
      const regItems = [
        ...baseItems.map((it) =>
          it.id === "ST-205"
            ? { ...it, release_status: { decision_id: "dec_rel_205", outcome: "released", target_kind: "hub" } }
            : it,
        ),
        { id: "ST-MULTI", ws: "ws_c2", no: 208, title: "多 PR 与无起因事项", state: { kind: "active" }, cycle: 1, revision: 1, delivery_revision: 0, delivery: [], waits: [], op_blockers: [], priority: "medium", star: false, archived: false, design_gate: false, project_id: "proj_ba", bot_id: "bot_claude", source: "chat", created: NOW - 10 * 60_000, updated: NOW - 1 * 60_000, goals: 1, tags: [], plan_done: 0, plan_total: 0, detail_stamp: 0, has_branch: false },
        { id: "ST-8F", ws: "ws_c2", no: 209, title: "8 文件懒加载测试", state: { kind: "active" }, cycle: 1, revision: 1, delivery_revision: 0, delivery: [], waits: [], op_blockers: [], priority: "medium", star: false, archived: false, design_gate: false, project_id: "proj_ba", bot_id: "bot_claude", source: "chat", created: NOW - 8 * 60_000, updated: NOW - 1 * 60_000, goals: 1, tags: [], plan_done: 0, plan_total: 0, detail_stamp: 0, has_branch: true },
      ]
      const regSessions = [
        ...baseSessions,
        { id: "sess_8f", ws: "ws_c2", no: 14, item_id: "ST-8F", bot_id: "bot_claude", harness: "claude", model: "claude-opus-4", cwd: "/srv/billing-api", title: "8 文件懒加载测试", status: "running", created: NOW - 8 * 60_000, updated: NOW - 1 * 60_000, readonly: false, busy: true, queued: 0 },
      ]
      await page.addInitScript(() => {
        localStorage.setItem("steve-lang", "zh-CN")
        localStorage.setItem("steve-onboarded", "1")
        localStorage.setItem("steve-theme", "light")
        localStorage.removeItem("steve-chat-rail")
        sessionStorage.removeItem("steve-chat-right-selection:ws_c2")
      })
      await page.route((u) => u.pathname === "/auth/hello" || u.pathname.startsWith("/api/"), async (route) => {
        const req = route.request()
        const u = new URL(req.url())
        const p = u.pathname
        if (p !== "/auth/hello" && p !== "/api/system/web-perf") {
          calls.push({ path: p, search: u.search })
        }
        const json = (v, status = 200) => route.fulfill({ status, contentType: "application/json", body: JSON.stringify(v) }).catch(() => {})
        if (p === "/auth/hello") return json({ name: "steve", api: 2, version: "0.4.12", login: { token: false, oidc: false } })
        if (p === "/api/stream") return route.continue({ url: `http://127.0.0.1:${ssePort}${p}${u.search}` })
        if (p === "/api/shell") return json({ version: "0.4.12", web_version: "0.4.12", owner: true, update: null, workspace: ws, workspaces: [ws], bots, allBots: bots.map((b) => ({ id: b.id, name: b.name, workspaces: ["ws_c2"] })), projects, tags: [], tagUses: {}, settings: { theme: "light", onboard: "done" }, devices: [], runtimes: [], notifications: [], notifySeen: 0 })
        if (p === "/api/snapshot") return json({ epoch: "ep1", rev: 1, cursor: "1", views: { decision: baseDecisions, item: regItems, session: regSessions, message: { views: chatMessages, next: null, rev: 1 } } })
        if (p === "/api/views") return json({ rev: 1, views: [], missing: [] })
        if (p === "/api/me") return json({ user: { id: "u1", name: "Alex Lin", email: "alex@example.test", role: "owner" }, version: "0.4.12", web_version: "0.4.12" })
        if (p === "/api/people/me/avatar") return route.fulfill({ status: 404, body: "" }).catch(() => {})
        if (p === "/api/plugins/themes") return json({ themes: [] })
        if (p === "/api/summary") return json({ ws: "ws_c2", workspace_name: ws.name, thinking: false, hold: null })
        if (p === "/api/notifications") return json([])
        if (p === "/api/conversations/channels") return json({ channels: [] })
        if (p === "/api/conversations") return json({ conversations: [], has_more: false, next_offset: null, total: 0 })
        if (p === "/api/calendar/sources") return json([])
        if (p === "/api/calendar/events") return json({ range: { from: "2026-12-06", to: "2026-12-07", tz: TZ, from_ms: at(0, 0, 0), to_ms: at(2, 0, 0) }, events: baseEvents, calendars: [{ id: "cal_work", name: "Engineering", scope: "mine", color: "#3b82f6", state: "ok", as_of: null, error: null }] })
        if (p === "/api/digest/bot") return json({ schedule_id: "sched_digest", digest_state: { state: "running" } })
        if (p === "/api/me/attention/since") return json({ seen_at: NOW, now: NOW, away_ms: 0, show: false, done_count: 0, new_todos_count: 0, inferred_todos_count: 0, new_decisions_count: 0 })
        if (p === "/api/me/attention/seen" && req.method() === "PUT") return json({ seen_at: NOW })
        if (p === "/api/digest/todos") return json({ todos: baseTodos })
        if (p === "/api/settings/models") return json({ steve: { bot_id: "steve", name: "Steve", harness: "claude", model: "claude-opus-4", bot_effort: null, runs_on: "claude", models: ["claude-opus-4"], effort: null, note: null, model_note: null }, harnesses: [], max: 3, purposes: [], agents: [] })
        if (p === "/api/items/ST-205") {
          return json({
            id: "ST-205", source: ["chat", "chat"], cwd: "/srv/billing-api", branch: "feat/concurrent-ledger-fetch",
            plan: [{ step: "拆出渠道分页游标接口", done: true }, { step: "推送分支并通过 CI 检查", done: false }],
            goalsList: [{ version: 1, text: "修复对账任务凌晨超时", created: NOW - 25 * 60_000 }],
            planRounds: [], timeline: [],
            artifacts: [{ id: "art_pr_218", kind: "pr", title: "PR #218 · 并发拉取对账流水", location: "https://github.com/acme/billing-api/pull/218", created: NOW - 4 * 60_000, delivery_id: null }],
            decisions: [{ id: "dec_rel_205", ws: "ws_c2", kind: "approve", subject_type: "release", subject_id: "rel_205", item_id: "ST-205", session_id: null, question: { kind: "raw", text: "发布合并 PR #218" }, draft: "", options: ["approve"], status: "resolved", result: { approved: true, outcome: "released", kind: "hub" }, release_status: { decision_id: "dec_rel_205", outcome: "released", target_kind: "hub" }, requested_by: "bot_claude", created: NOW - 4 * 60_000, resolved: NOW - 3 * 60_000, undo_until: null, space_id: null, tier: "decide", folded: null, revision: 2 }],
            dependents: [], annotations: [], thread: { follow: true, origin_msg: "m_origin_205" },
          })
        }
        if (p === "/api/items/ST-MULTI") {
          return json({
            id: "ST-MULTI", source: ["chat", "chat"], cwd: "/srv/billing-api", branch: null,
            plan: [], goalsList: [{ version: 1, text: "DO NOT SHOW GOAL AS ORIGIN", created: NOW - 10 * 60_000 }],
            planRounds: [],
            timeline: [
              { id: 1, ts: NOW - 5 * 60_000, actor: "steve", kind: "dispatch", text: '{"raw_dispatch":true}', session_id: null },
              { id: 2, ts: NOW - 4 * 60_000, actor: "steve", kind: "progress", text: "正在同步多 PR", session_id: null },
            ],
            artifacts: [
              { id: "art_p1", kind: "pr", title: "Update docs", location: "javascript:alert(1)", created: NOW - 3 * 60_000, delivery_id: null },
              { id: "art_p2", kind: "pr", title: "MR !42 · GitLab fix", location: "https://gitlab.example/a/b/-/merge_requests/42", created: NOW - 2 * 60_000, delivery_id: null },
            ],
            decisions: [], dependents: [], annotations: [], thread: null,
          })
        }
        if (p === "/api/items/ST-8F") return json({ id: "ST-8F", source: ["chat", "chat"], cwd: "/srv/billing-api", branch: "feat/8-files", plan: [], goalsList: [], planRounds: [], timeline: [], artifacts: [], decisions: [], dependents: [], annotations: [], thread: null })
        if (p === "/api/items/ST-205/git") return json({ status: "ready", branch: "feat/concurrent-ledger-fetch", base: "origin/main", worktree: "/srv/billing-api", head: "dead205", dirty: true, dirty_files: 3, merged: false, commits: [], total_commits: 1, omitted_commits: 0, files: [{ path: "src/worker/reconcile.rs", status: "modified", added: 8, removed: 3, binary: false }, { path: "src/worker/reconcile_test.rs", status: "modified", added: 9, removed: 0, binary: false }, { path: "src/config/limits.rs", status: "modified", added: 6, removed: 1, binary: false }], total_files: 3, omitted_files: 0, total_added: 23, total_removed: 4, truncated: false })
        if (p === "/api/items/ST-8F/git") {
          const files = Array.from({ length: 8 }, (_, i) => ({ path: `src/f${i + 1}.rs`, status: "modified", added: 1, removed: 0, binary: false }))
          return json({ status: "ready", branch: "feat/8-files", base: "origin/main", worktree: "/srv/billing-api", head: "dead8f", dirty: true, dirty_files: 8, merged: false, commits: [], total_commits: 1, omitted_commits: 0, files, total_files: 12, omitted_files: 4, total_added: 8, total_removed: 0, truncated: true })
        }
        if (p === "/api/items/ST-205/git/diff") {
          const fp = u.searchParams.get("path")
          return json({ status: "ready", path: fp, old_path: null, added: 6, removed: 1, binary: false, truncated: false, patch: fp === "src/worker/reconcile.rs" ? patchReconcile : fp === "src/config/limits.rs" ? patchLimits : patchTest })
        }
        if (p === "/api/items/ST-8F/git/diff") {
          const fp = u.searchParams.get("path")
          return json({ status: "ready", path: fp, old_path: null, added: 1, removed: 0, binary: false, truncated: false, patch: `@@ -1 +1,2 @@\n+// changed ${fp}` })
        }
        if (/^\/api\/items\/[^/]+\/git$/.test(p)) return json({ status: "no_branch", branch: null, base: null, worktree: null, head: null, dirty: false, dirty_files: 0, merged: false, commits: [], total_commits: 0, omitted_commits: 0, files: [], total_files: 0, omitted_files: 0, total_added: 0, total_removed: 0, truncated: false })
        if (p === "/api/sessions/sess_205/events") return json({ events: buildTranscriptEvents(M4_ACTION_COUNT), next: null })
        if (/^\/api\/sessions\/[^/]+\/events$/.test(p)) return json({ events: [], next: null })
        if (/^\/api\/sessions\/[^/]+\/queued$/.test(p)) return json([])
        return route.fulfill({ status: 404, json: {} }).catch(() => {})
      })
      return calls
    }

    const regFailures = []
    const check = async (name, fn) => {
      try {
        await fn()
      } catch (err) {
        regFailures.push(`${name}: ${err?.message ?? String(err)}`)
      }
    }

    const ctx = await browser.newContext({ viewport: { width: 1512, height: 982 }, colorScheme: "light", reducedMotion: "reduce", locale: "zh-CN", timezoneId: TZ })
    try {
      const page = await ctx.newPage()
      page.setDefaultTimeout(10_000)
      await page.clock.setFixedTime(NOW)
      page.on("pageerror", (e) => errors.push(`regressions: ${e.message}`))
      const calls = await mountReg(page)
      await page.goto(`${base}/#/`)
      await page.locator('[data-chat-right-panel="today"]').waitFor()
      await page.locator('[data-chat-right-today-event="ev_arch"]').waitFor()

      await check("M6 Today checklist omits ended meetings & hourly grid", async () => {
        assert.equal(await page.locator('[data-chat-right-now-bar]').count(), 0)
        assert.equal(await page.locator('[data-chat-right-today-event="ev_standup"]').count(), 0)
        assert.equal(await page.locator('[data-chat-right-today-event="ev_arch"]').count(), 1)
        const evTime = (await page.locator('[data-chat-right-today-event="ev_arch"] [data-chat-right-event-time]').innerText()).trim()
        assert.equal(evTime, "14:00–15:00")
      })

      await check("M5.2 initial close focus", async () => {
        try {
          await page.locator('[data-rail-close]').focus()
          await page.keyboard.press("Enter")
          await page.waitForFunction(() => !document.querySelector('[data-side-panel]'))
          const tag = await page.evaluate(() => ({ tag: document.activeElement?.tagName, isToggle: Boolean(document.activeElement?.hasAttribute("data-rail-toggle")) }))
          assert.equal(tag.isToggle, true, `expected focus on [data-rail-toggle], got ${JSON.stringify(tag)}`)
        } finally {
          if (!(await page.locator('[data-side-panel]').count())) {
            await page.locator('[data-rail-toggle]').click()
            await page.locator('[data-chat-right-panel="today"]').waitFor()
          }
        }
      })

      // Running and Idle start collapsed by default -> expand both before inspecting ST-205 / ST-MULTI
      await page.locator('[data-chat-todos-group-toggle="running"]').click()
      await page.locator('[data-chat-todos-group-toggle="idle"]').click()
      await page.locator('[data-chat-todo-row="item:ST-205"] a').focus()
      await page.keyboard.press("Enter")
      await page.locator('[data-chat-right-panel="overview"]').waitFor()
      await page.locator('[data-chat-right-pr="art_pr_218"]').waitFor()
      await page.locator('[data-chat-right-branch]').waitFor()
      await page.waitForFunction((expected) => (document.querySelector('[data-chat-right-actions-total]')?.getAttribute("data-chat-right-actions-total") ?? "0") === String(expected), M4_ACTION_COUNT)

      await check("M1 no fake CI badge & M6 flat outputs", async () => {
        const outText = await page.locator('[data-chat-right-section="outputs"]').innerText()
        assert.equal(outText.includes("CI 通过"), false, `must not mislabel release outcome as CI 通过: ${outText}`)
        assert.ok(outText.includes("已发布"), `must show real release label 已发布: ${outText}`)
        const branchShadow = await page.locator('[data-chat-right-branch]').evaluate((el) => getComputedStyle(el).boxShadow)
        assert.equal(branchShadow, "none", `overview outputs should be flat without lift shadow, got ${branchShadow}`)
      })

      await check("M4 SSE preserves expanded actions", async () => {
        const initialVisible = Number(await page.locator('[data-chat-right-actions-count]').getAttribute("data-chat-right-actions-count"))
        assert.ok(initialVisible >= 2 && initialVisible < M4_ACTION_COUNT && initialVisible <= 28, `expected collapsed count in [2, 28] < ${M4_ACTION_COUNT}, got ${initialVisible}`)
        assert.equal(await page.locator('[data-chat-right-actions-toggle]').count(), 1, "expand toggle must be present when action count exceeds MAX_VISIBLE_ACTIONS")
        await page.locator('[data-chat-right-actions-toggle]').click()
        await page.waitForFunction((expected) => document.querySelector('[data-chat-right-actions-count]')?.getAttribute("data-chat-right-actions-count") === String(expected), M4_ACTION_COUNT)
        sendSse({
          type: "event",
          session_id: "sess_205",
          seq: M4_ACTION_COUNT + 2,
          kind: "tool",
          data: { tool: { id: `tool_${M4_ACTION_COUNT + 1}`, origin: "harness", name: "Read", category: "read", title: "Read README.md", target: "README.md", phase: "succeeded", action: { type: "tool", args: { path: "README.md" } } } },
        })
        await page.waitForFunction((expected) => document.querySelector('[data-chat-right-actions-total]')?.getAttribute("data-chat-right-actions-total") === String(expected), M4_ACTION_COUNT + 1)
        const vis = await page.locator('[data-chat-right-actions-count]').getAttribute("data-chat-right-actions-count")
        assert.equal(vis, String(M4_ACTION_COUNT + 1), `expanded list must stay expanded after SSE tool event, got ${vis}`)

        // Switching to another item and back must collapse the expanded state cleanly.
        await page.locator('[data-chat-todo-row="item:ST-MULTI"]').click()
        await page.locator('[data-chat-right-panel="overview"]').waitFor()
        await page.waitForFunction(() => document.querySelector('[data-chat-right-section="outputs"]')?.textContent?.includes("Update docs"))
        const git205Reload = page.waitForResponse(
          (res) =>
            new URL(res.url()).pathname === "/api/items/ST-205/git"
            && res.request().method() === "GET",
        )
        await page.locator('[data-chat-todo-row="item:ST-205"] a').focus()
        await page.keyboard.press("Enter")
        await page.locator('[data-chat-right-panel="overview"]').waitFor()
        await page.locator('[data-chat-right-branch]').waitFor()
        await page.waitForFunction((minTotal) => Number(document.querySelector('[data-chat-right-actions-total]')?.getAttribute("data-chat-right-actions-total") ?? "0") >= minTotal, M4_ACTION_COUNT)
        const resetTotal = Number(await page.locator('[data-chat-right-actions-total]').getAttribute("data-chat-right-actions-total"))
        const resetVisible = Number(await page.locator('[data-chat-right-actions-count]').getAttribute("data-chat-right-actions-count"))
        assert.ok(resetVisible >= 2 && resetVisible < resetTotal && resetVisible <= 28, `item switch must reset expanded state, got ${resetVisible}/${resetTotal}`)
        assert.equal(await page.locator('[data-chat-right-actions-toggle]').count(), 1, "expand toggle must reappear after item switch collapse")
        assert.equal((await git205Reload).status(), 200, "switching back to ST-205 must settle /git before M7")
      })

      await check("M7 no redundant /git fetch on tab switch & M6 1280 single-line summary", async () => {
        const before = calls.filter((c) => c.path === "/api/items/ST-205/git").length
        assert.ok(before > 0, "expected /api/items/ST-205/git to be fetched before tab switching")
        await page.locator('[data-seg="changes"]').click()
        await page.locator('[data-chat-right-panel="changes"]').waitFor()
        await page.waitForTimeout(150)
        await page.locator('[data-seg="overview"]').click()
        await page.locator('[data-chat-right-panel="overview"]').waitFor()
        await page.waitForTimeout(150)
        await page.locator('[data-seg="changes"]').click()
        await page.locator('[data-chat-right-panel="changes"]').waitFor()
        await page.waitForTimeout(150)
        const after = calls.filter((c) => c.path === "/api/items/ST-205/git").length
        assert.equal(after, before, `tab switching re-fetched /git (${before} -> ${after})`)

        try {
          await page.setViewportSize({ width: 1280, height: 800 })
          await page.waitForTimeout(100)
          const wrap = await page.evaluate(() => {
            const row = document.querySelector('[data-chat-right-diff-summary] > div')
            if (!row || row.children.length < 2) return null
            const a = row.children[0].getBoundingClientRect()
            const b = row.children[row.children.length - 1].getBoundingClientRect()
            return { topDiff: Math.abs(a.top - b.top) }
          })
          assert.ok(wrap && wrap.topDiff < 8, `1280 changes summary wrapped onto 2 lines: ${JSON.stringify(wrap)}`)
        } finally {
          await page.setViewportSize({ width: 1512, height: 982 })
        }
      })

      await check("M5.1 clear target focus restore (1512)", async () => {
        await page.locator('[data-chat-right-clear]').focus()
        await page.keyboard.press("Enter")
        await page.locator('[data-chat-right-panel="today"]').waitFor()
        const active = await page.evaluate(() => document.activeElement?.tagName)
        assert.notEqual(active, "BODY", "clearing target must not drop focus to BODY")
      })

      await page.locator('[data-chat-todo-row="item:ST-MULTI"]').click()
      await page.locator('[data-chat-right-panel="overview"]').waitFor()
      await page.waitForFunction(() => document.querySelector('[data-chat-right-section="outputs"]')?.textContent?.includes("Update docs"))

      await check("M2 unsafe PR URL / no PR #0 / multi-PR preserved", async () => {
        const outText = await page.locator('[data-chat-right-section="outputs"]').innerText()
        assert.equal(outText.includes("PR #0"), false, `must not fabricate PR #0: ${outText}`)
        assert.ok(outText.includes("GitLab fix"), `second PR must not be swallowed: ${outText}`)
        const pr1Count = await page.locator('[data-chat-right-pr="art_p1"]').count()
        const pr2Count = await page.locator('[data-chat-right-pr="art_p2"]').count()
        assert.equal(pr1Count, 1, "first PR row must use artifact id art_p1")
        assert.equal(pr2Count, 1, "second PR row must use artifact id art_p2")
        assert.equal(await page.locator('[data-chat-right-pr="art_p1"] button').count(), 0, "unsafe javascript: PR link must be omitted")
        assert.equal(await page.locator('[data-chat-right-pr="art_p2"] button').count(), 1, "safe GitLab PR link must still render")
      })

      await check("M3 no goals fallback for origin & no dispatch JSON / raw English kind in actions", async () => {
        const originText = await page.locator('[data-chat-right-section="origin"]').innerText()
        assert.ok(originText.includes("找不到起因"), `missing origin_msg must render 找不到起因, got: ${originText}`)
        assert.equal(originText.includes("DO NOT SHOW GOAL AS ORIGIN"), false, "must not fall back to goals")
        const actText = await page.locator('[data-chat-right-section="actions"]').innerText()
        assert.equal(actText.includes("raw_dispatch"), false, `must not expose raw dispatch payload: ${actText}`)
        assert.equal(actText.includes("progress"), false, `must localize timeline kind rather than showing raw English progress: ${actText}`)
        assert.ok(actText.includes("进展"), `expected localized timeline verb 进展, got: ${actText}`)
      })

      await check("M7 lazy /git/diff + S3 total_files", async () => {
        await page.locator('[data-chat-todo-row="item:ST-8F"]').click()
        await page.locator('[data-chat-right-panel="overview"]').waitFor()
        await page.locator('[data-seg="changes"]').click()
        await page.locator('[data-chat-right-diff-files]').waitFor()
        for (let i = 1; i <= INITIAL_EAGER_DIFF_FILES; i += 1) {
          const fp = `src/f${i}.rs`
          await page.waitForFunction(
            (p) => document.querySelector(`[data-chat-right-diff-card="${p}"]`)?.textContent?.includes(`changed ${p}`),
            fp,
          )
        }
        const summaryText = await page.locator('[data-chat-right-diff-summary]').innerText()
        assert.ok(summaryText.includes("12 个文件"), `expected git.total_files (12 个文件), got: ${summaryText}`)
        const initialDiffs = calls.filter((c) => c.path === "/api/items/ST-8F/git/diff")
        assert.ok(
          initialDiffs.length > 0 && initialDiffs.length <= INITIAL_EAGER_DIFF_FILES,
          `expected lazy initial diffs <= ${INITIAL_EAGER_DIFF_FILES}, got ${initialDiffs.length}`,
        )
        assert.equal(initialDiffs.some((c) => c.search.includes("f8.rs")), false, "8th file diff should not be fetched upfront")
        const f8DiffResponse = page.waitForResponse((res) => {
          const u = new URL(res.url())
          return u.pathname === "/api/items/ST-8F/git/diff" && u.searchParams.get("path") === "src/f8.rs"
        })
        await page.locator('[data-chat-right-file-jump="src/f8.rs"]').click()
        assert.equal((await f8DiffResponse).status(), 200, "jumping to src/f8.rs must fetch its lazy diff")
        await page.waitForFunction(() => document.querySelector('[data-chat-right-diff-card="src/f8.rs"]')?.textContent?.includes("changed src/f8.rs"))
      })

      await check("M5.3 1120 overlay Escape & clear focus restore", async () => {
        await page.setViewportSize({ width: 1120, height: 800 })
        await page.locator('[data-chat-todo-row="item:ST-205"] a').focus()
        await page.keyboard.press("Enter")
        await page.locator('[data-rail-overlay="true"]').waitFor()
        await page.locator('[data-chat-right-clear]').focus()
        await page.keyboard.press("Enter")
        await page.locator('[data-chat-right-panel="today"]').waitFor()
        const tagAfterClear = await page.evaluate(() => document.activeElement?.tagName)
        assert.notEqual(tagAfterClear, "BODY", "1120 clear must not drop focus to BODY")
        await page.keyboard.press("Escape")
        await page.locator('[data-rail-overlay="true"]').waitFor({ state: "detached" })
        const tagAfterEsc = await page.evaluate(() => document.activeElement?.tagName)
        assert.notEqual(tagAfterEsc, "BODY", "1120 overlay Escape must restore focus instead of BODY")
      })

      assert.deepEqual(regFailures, [], `M1-M7 regression failures:\n${regFailures.join("\n")}`)
    } finally {
      await ctx.close()
      sseServer.close()
    }
  }

  /* ── 6. Dense Today timeline non-overlap, clustering popover & truthful analysis report states ── */
  {
    const mkReport = (no, title, h, m, state = "available", extra = {}) => ({
      id: `ST-${no}`,
      ws: "ws_c2",
      no,
      title,
      state: { kind: "closed", outcome: "finished", by: "rule" },
      cycle: 1,
      revision: 1,
      delivery_revision: 0,
      delivery: [],
      waits: [],
      op_blockers: [],
      priority: "medium",
      star: false,
      archived: false,
      design_gate: false,
      project_id: "proj_ba",
      bot_id: "steve",
      source: "sig",
      created: at(0, h, m) - 60_000,
      updated: at(0, h, m),
      goals: 1,
      tags: [],
      plan_done: 0,
      plan_total: 0,
      detail_stamp: 0,
      has_branch: false,
      is_analysis_report: true,
      analysis_report: { kind: "pr_review", state, ...extra },
    })
    const mkDone = (no, title, h, m) => ({
      id: `ST-${no}`,
      ws: "ws_c2",
      no,
      title,
      state: { kind: "closed", outcome: "finished", by: "owner" },
      cycle: 1,
      revision: 1,
      delivery_revision: 0,
      delivery: [],
      waits: [],
      op_blockers: [],
      priority: "medium",
      star: false,
      archived: false,
      design_gate: false,
      project_id: "proj_oh",
      bot_id: "steve",
      source: "chat",
      created: at(0, h, m) - 300_000,
      updated: at(0, h, m),
      goals: 1,
      tags: [],
      plan_done: 2,
      plan_total: 2,
      detail_stamp: 0,
      has_branch: false,
    })

    const denseItems = [
      // 3 in 09:00 hour -> clustered
      mkReport(401, "PR 评审 #401 acme/demo-app", 9, 5, "available"),
      mkReport(402, "PR 评审 #402 acme/demo-app", 9, 18, "done", { url: "https://github.com/acme/demo-app/pull/402#issuecomment-1" }),
      mkDone(403, "核对发布检查", 9, 32),
      // 5 in 12:00 hour -> clustered
      mkReport(404, "PR 评审 #404 acme/demo-app", 12, 2, "available"),
      mkReport(405, "PR 评审 #405 acme/demo-app", 12, 10, "approval"),
      mkReport(406, "PR 评审 #406 acme/demo-app", 12, 19, "available"),
      mkReport(407, "PR 评审 #407 acme/demo-app", 12, 31, "stale"),
      mkDone(408, "清理过期配置", 12, 45),
      // Standalone PR review report (well-spaced at 14:30)
      mkReport(410, "PR 评审 #410 acme/demo-app", 14, 30, "available"),
      // Standalone ordinary item whose title starts with "PR 评审" — must STILL say 办完!
      mkDone(411, "PR 评审会议纪要", 15, 20),
      // 4 consecutive evening items after 18:00 -> clustered without end-of-day pile-up
      mkReport(412, "PR 评审 #412 acme/demo-app", 18, 5, "available"),
      mkReport(413, "PR 评审 #413 acme/demo-app", 18, 16, "available"),
      mkReport(414, "PR 评审 #414 acme/demo-app", 18, 30, "available"),
      mkReport(415, "PR 评审 #415 acme/demo-app", 18, 48, "failed", { error: "GitHub 403" }),
      // Report marker beside 16:00-17:00 meeting
      mkReport(416, "PR 评审 #416 acme/demo-app", 16, 35, "available"),
      // Ordinary done item beside short 13:00-13:15 meeting (visual height >= 22px -> overlaps 13:42 slot)
      mkDone(417, "补齐配置文件", 13, 42),
      // Ordinary done item beside two side-by-side cols=2 meetings at 10:00-11:00 / 10:00-10:30
      mkDone(418, "核对发布脚本", 10, 45),
      // Open (reopened) item with an analysis_report attached: UI must show live open status, NOT report status
      {
        ...mkReport(419, "PR 评审 #419 acme/demo-app", 15, 0, "available"),
        state: { kind: "open", run: "run_419" },
      },
    ]
    const denseEvents = [
      {
        id: "ev_dense_sync_1",
        meeting_id: "m_dense_sync_1",
        calendar: { id: "cal_work", name: "Engineering", scope: "mine", color: "#3b82f6" },
        title: "周会同步",
        all_day: false,
        start_ms: at(0, 19, 0),
        end_ms: at(0, 20, 0),
        start: "2026-12-06 19:00",
        end: "2026-12-06 20:00",
        status: "confirmed",
        busy_only: false,
        location: "Zoom",
        version: 1,
      },
      {
        id: "ev_dense_sync_2",
        meeting_id: "m_dense_sync_2",
        calendar: { id: "cal_work", name: "Engineering", scope: "mine", color: "#3b82f6" },
        title: "架构串讲",
        all_day: false,
        start_ms: at(0, 19, 15),
        end_ms: at(0, 19, 45),
        start: "2026-12-06 19:15",
        end: "2026-12-06 19:45",
        status: "confirmed",
        busy_only: false,
        location: "Room A",
        version: 1,
      },
      {
        id: "ev_dense_short",
        meeting_id: "m_dense_short",
        calendar: { id: "cal_work", name: "Engineering", scope: "mine", color: "#3b82f6" },
        title: "15分钟快会",
        all_day: false,
        start_ms: at(0, 20, 15),
        end_ms: at(0, 20, 30),
        start: "2026-12-06 20:15",
        end: "2026-12-06 20:30",
        status: "confirmed",
        busy_only: false,
        location: "Meet",
        version: 1,
      },
      {
        id: "ev_dense_review",
        meeting_id: "m_dense_review",
        calendar: { id: "cal_work", name: "Engineering", scope: "mine", color: "#3b82f6" },
        title: "设计评审会议",
        all_day: false,
        start_ms: at(0, 21, 0),
        end_ms: at(0, 22, 0),
        start: "2026-12-06 21:00",
        end: "2026-12-06 22:00",
        status: "confirmed",
        busy_only: false,
        location: "Room B",
        version: 1,
      },
    ]

    const denseNow = at(0, 18, 50)
    const denseNotifications = [
      { id: "n_info_unread", kind: "system", level: "info", text: "工作区定时规则已同步", item_id: null, created: denseNow - 5 * 60_000 },
      { id: "n_419", kind: "system", level: "fail", text: "预检记录：依赖告警已记录", item_id: null, created: denseNow - 15 * 60_000 },
    ]
    const denseMessages = [
      { id: "m_notice_419", ws: "ws_c2", author: "steve", text: "预检记录：依赖告警已记录", item_id: null, created: denseNow - 15 * 60_000, meta: { notice: { kind: "system", level: "fail", ref: "n_419" } } },
    ]
    let denseEventsOverride = null
    let denseNotificationsOverride = null
    let denseMessagesOverride = null
    let denseSeenAt = null
    let readNoticeCalls = 0
    let readNoticeStatus = 200
    const commentDraftCalls = []
    const mountDense = async (page, { preserveRailPref = false } = {}) => {
      await page.addInitScript(({ preserve, seenAt }) => {
        localStorage.setItem("steve-lang", "zh-CN")
        localStorage.setItem("steve-onboarded", "1")
        localStorage.setItem("steve-theme", "light")
        if (!preserve) localStorage.removeItem("steve-chat-rail")
        if (seenAt != null) localStorage.setItem("steve-seen", String(seenAt))
        else localStorage.removeItem("steve-seen")
        sessionStorage.removeItem("steve-chat-right-selection:ws_c2")
      }, { preserve: preserveRailPref, seenAt: denseSeenAt })
      await page.route((u) => u.pathname === "/auth/hello" || u.pathname.startsWith("/api/"), async (route) => {
        const req = route.request()
        const u = new URL(req.url())
        const p = u.pathname
        const json = (v, status = 200) => route.fulfill({ status, contentType: "application/json", body: JSON.stringify(v) }).catch(() => {})
        if (p === "/auth/hello") return json({ name: "steve", api: 2, version: "0.4.12", login: { token: false, oidc: false } })
        if (p === "/api/stream") return
        if (p === "/api/shell") return json({ version: "0.4.12", web_version: "0.4.12", owner: true, me: { user_id: "u1", name: "Alex Lin", login: "alex", email: "alex@example.test", role: "owner" }, update: null, workspace: ws, workspaces: [ws], bots, allBots: bots.map((b) => ({ id: b.id, name: b.name, workspaces: ["ws_c2"] })), projects, tags: [], tagUses: {}, settings: { theme: "light", onboard: "done", awayH: "1" }, devices: [], runtimes: [], notifications: denseNotificationsOverride ?? denseNotifications, notifySeen: denseNow - 30 * 60_000 })
        if (p === "/api/snapshot") return json({ epoch: "ep1", rev: 1, cursor: "1", views: { decision: [], item: denseItems, session: [], message: { views: denseMessagesOverride ?? denseMessages, next: null, rev: 1 } } })
        if (p === "/api/views") return json({ rev: 1, views: [], missing: [] })
        if (p === "/api/me") return json({ user: { id: "u1", name: "Alex Lin", email: "alex@example.test", role: "owner" }, version: "0.4.12", web_version: "0.4.12" })
        if (p === "/api/people/me/avatar") return route.fulfill({ status: 404, body: "" }).catch(() => {})
        if (p === "/api/plugins/themes") return json({ themes: [] })
        if (p === "/api/summary") return json({ ws: "ws_c2", workspace_name: ws.name, thinking: false, hold: null })
        if (p === "/api/notifications") return json(denseNotificationsOverride ?? denseNotifications)
        if (p === "/api/notifications/read" && req.method() === "POST") {
          readNoticeCalls += 1
          if (readNoticeStatus >= 400) return json({ error: "read notifications unavailable" }, readNoticeStatus)
          return json({ seen: denseNow })
        }
        if (p === "/api/conversations/channels") return json({ channels: [] })
        if (p === "/api/conversations") return json({ conversations: [], has_more: false, next_offset: null, total: 0 })
        if (p === "/api/calendar/sources") return json([])
        if (p === "/api/calendar/events") return json({ range: { from: "2026-12-06", to: "2026-12-07", tz: TZ, from_ms: at(0, 0, 0), to_ms: at(2, 0, 0) }, events: denseEventsOverride ?? denseEvents, calendars: [{ id: "cal_work", name: "Engineering", scope: "mine", color: "#3b82f6", state: "ok", as_of: null, error: null }] })
        if (p === "/api/digest/bot") return json({ schedule_id: "sched_digest", digest_state: { state: "running" } })
        if (p === "/api/me/attention/since") {
          return json({
            seen_at: denseSeenAt ?? denseNow,
            now: denseNow,
            away_ms: denseSeenAt != null ? Math.max(0, denseNow - denseSeenAt) : 0,
            show: denseSeenAt != null && denseNow - denseSeenAt >= 30 * 60_000,
            done_count: 5,
            new_todos_count: denseSeenAt != null ? 2 : 0,
            inferred_todos_count: denseSeenAt != null ? 1 : 0,
            new_decisions_count: 0,
          })
        }
        if (p === "/api/me/attention/seen" && req.method() === "PUT") return json({ seen_at: denseNow })
        if (p === "/api/digest/todos") return json({ todos: [] })
        if (p === "/api/settings/models") return json({ steve: { bot_id: "steve", name: "Steve", harness: "claude", model: "claude-opus-4", bot_effort: null, runs_on: "claude", models: ["claude-opus-4"], effort: null, note: null, model_note: null }, harnesses: [], max: 3, purposes: [], agents: [] })
        if (p === "/api/github/analysis/ST-410/comment-draft" && req.method() === "POST") {
          commentDraftCalls.push(p)
          return json({ id: "dec_draft_410" })
        }
        if (/^\/api\/items\/ST-\d+$/.test(p)) {
          const id = p.split("/").pop()
          const it = denseItems.find((x) => x.id === id)
          return json({
            id,
            source: [it.source, it.source],
            cwd: "/srv/billing-api",
            branch: null,
            plan: [],
            goalsList: [{ version: 1, text: it.title, created: it.created }],
            planRounds: [],
            timeline: [{ id: 1, ts: it.updated, actor: "steve", kind: "sys", text: "Bot 已生成内部分析报告；没有写回 GitHub。", session_id: null }],
            artifacts: [],
            decisions: [],
            dependents: [],
            annotations: [],
            thread: null,
          })
        }
        if (/^\/api\/items\/[^/]+\/git$/.test(p)) return json({ status: "no_branch", branch: null, base: null, worktree: null, head: null, dirty: false, dirty_files: 0, merged: false, commits: [], total_commits: 0, omitted_commits: 0, files: [], total_files: 0, omitted_files: 0, total_added: 0, total_removed: 0, truncated: false })
        if (/^\/api\/items\/[^/]+\/workflow$/.test(p)) return json({ run: null })
        if (/^\/api\/stats\/items\/[^/]+$/.test(p)) {
          const id = p.split("/").pop()
          return json({ item_id: id, no: 410, title: id, status: "done", age_ms: 0, usage: { coverage: { state: "complete", expected: 0, reported: 0, complete: 0, pending: 0, unavailable: 0, total: 0, input: 0, output: 0, cache_read: 0, cache_write: 0, cost_reported: 0 }, input: 0, output: 0, cache_read: 0, cache_write: 0, reasoning: 0, total: 0, hit_rate: null, est: 0, reported: 0, unpriced_tokens: 0 }, facts: { created: 0, first_turn: null, first_deliver: null, last_deliver: null, accepted: null, done_at: null, dropped_at: null, lead_ms: null, cycle_ms: null, wait_ms: null, agent_ms: null, turns: 0, delivers: 0, reworks: 0, first_pass: null, fails: 0, stalls: 0, releases: 0, release_fails: 0, decisions: 0 } })
        }
        if (/^\/api\/sessions\/[^/]+\/events$/.test(p)) return json({ events: [], next: null })
        if (/^\/api\/sessions\/[^/]+\/queued$/.test(p)) return json([])
        return route.fulfill({ status: 404, json: {} }).catch(() => {})
      })
    }

    const assertScheduleLayout = async (page, label) => {
      const layout = await page.evaluate(() => {
        const events = [...document.querySelectorAll('[data-chat-right-today-event]')].map((el) => {
          const r = el.getBoundingClientRect()
          const titleEl = el.querySelector('[data-chat-right-event-title]')
          const titleRect = titleEl ? titleEl.getBoundingClientRect() : null
          const timeEl = el.querySelector('[data-chat-right-event-time]')
          const timeRect = timeEl ? timeEl.getBoundingClientRect() : null
          const rowEl = el.querySelector('[data-chat-right-event-row]')
          const timeClippedByRow = Boolean(
            rowEl && timeRect && timeRect.right > rowEl.getBoundingClientRect().right + 1,
          )
          return {
            id: el.getAttribute("data-chat-right-today-event"),
            top: r.top,
            bottom: r.bottom,
            left: r.left,
            right: r.right,
            hasTitleEl: Boolean(titleEl),
            hasTimeEl: Boolean(timeEl),
            titleText: titleEl ? titleEl.textContent.trim() : "",
            titleWidth: titleRect ? titleRect.width : 0,
            timeText: timeEl ? timeEl.textContent.trim() : "",
            timeWidth: timeRect ? timeRect.width : 0,
            timeOverflow:
              timeClippedByRow ||
              (timeEl ? timeEl.scrollWidth > timeEl.clientWidth + 1 : true),
          }
        })
        return { events }
      })
      const rectsOverlap = (a, b) =>
        a.left < b.right - 0.5 && a.right > b.left + 0.5 && a.top < b.bottom - 0.5 && a.bottom > b.top + 0.5
      assert.equal(layout.events.length, 4, `${label}: expected all 4 meetings on Today schedule`)
      for (const ev of layout.events) {
        assert.equal(ev.hasTitleEl, true, `${label}: meeting ${ev.id} missing [data-chat-right-event-title]`)
        assert.equal(ev.hasTimeEl, true, `${label}: meeting ${ev.id} missing [data-chat-right-event-time]`)
        assert.ok(
          ev.titleWidth >= 24 && ev.titleText.length > 0 && !/^\d{2}:\d{2}/.test(ev.titleText),
          `${label}: meeting ${ev.id} title squeezed or replaced by timestamp (titleWidth=${ev.titleWidth}, titleText=${JSON.stringify(ev.titleText)})`,
        )
        assert.ok(
          ev.timeWidth >= 24 && !ev.timeOverflow,
          `${label}: meeting ${ev.id} start time clipped or missing (timeWidth=${ev.timeWidth}, timeText=${JSON.stringify(ev.timeText)}, overflow=${ev.timeOverflow})`,
        )
      }
      for (let i = 0; i < layout.events.length; i += 1) {
        for (let j = i + 1; j < layout.events.length; j += 1) {
          const a = layout.events[i]
          const b = layout.events[j]
          assert.equal(
            rectsOverlap(a, b),
            false,
            `${label}: meeting ${a.id} overlaps meeting ${b.id}`,
          )
        }
      }
    }

    const ctx = await browser.newContext({ viewport: { width: 1440, height: 900 }, colorScheme: "light", reducedMotion: "reduce", locale: "zh-CN", timezoneId: TZ })
    try {
      const page = await ctx.newPage()
      page.setDefaultTimeout(10_000)
      await page.clock.setFixedTime(denseNow)
      page.on("pageerror", (e) => errors.push(`dense-desktop: ${e.message}`))
      await mountDense(page)
      await page.goto(`${base}/#/`)
      await page.locator('[data-chat-right-panel="today"]').waitFor()
      await page.locator('[data-chat-right-today-event="ev_dense_sync_1"]').waitFor()
      await page.evaluate(() => document.fonts.ready)

      // Schedule-only timeline & header without manual counts at 1440px AND 1280px
      await assertScheduleLayout(page, "1440-today")
      const headerText = await page.locator('[data-rail-head]').innerText()
      assert.ok(headerText.includes("今天"), `header must include 今天, got: ${headerText}`)
      assert.equal(/场会议|项已办|份报告/.test(headerText), false, `header must omit manual counts, got: ${headerText}`)
      const assertFooterCounts = async (vpLabel) => {
        const doneInfo = await page.evaluate(() => {
          const doneGroup = document.querySelector('[data-chat-todos-group="done"]')
          const doneNum = doneGroup?.querySelector('[data-chat-todos-done-count]')?.textContent?.trim() ?? ""
          const foot = document.querySelector('[data-chat-todos-footer]')
          return {
            doneNum,
            hasAllLink: Boolean(foot?.querySelector('[data-chat-todos-all-items]')),
            scrollWidth: foot ? foot.scrollWidth : 0,
            clientWidth: foot ? foot.clientWidth : 0,
          }
        })
        assert.equal(doneInfo.doneNum, "5", `${vpLabel}: done today count must exclude reports, got ${JSON.stringify(doneInfo)}`)
        assert.equal(doneInfo.hasAllLink, true, `${vpLabel}: footer must keep All items link`)
        assert.ok(doneInfo.scrollWidth <= doneInfo.clientWidth + 1, `${vpLabel}: footer overflows: ${JSON.stringify(doneInfo)}`)
      }
      await assertFooterCounts("1440-footer")

      await page.setViewportSize({ width: 1280, height: 800 })
      await page.locator('[data-chat-right-panel="today"]').waitFor()
      await assertScheduleLayout(page, "1280-today")
      await assertFooterCounts("1280-footer")
      await page.setViewportSize({ width: 1440, height: 900 })

      // Today panel never auto-renders notices or unread dot on initial load despite unread + pinned notifications
      assert.equal(await page.locator('[data-chat-right-panel="today"] [data-rail-notices]').count(), 0, "Today must omit notices until requested")
      assert.equal(await page.locator('[data-rail-toggle] [data-unread]').count(), 0, "Chat Today toggle must not show unread dot")
      await page.waitForTimeout(NOTICE_READ_DWELL_WAIT_MS)
      assert.equal(readNoticeCalls, 0, "readNotices must not fire when notices section is hidden")

      // Left-rail expandable 今天完成 (capped at DONE_VISIBLE_MAX=3 initially, then expand all 5): newest-first, none duplicated in Today
      await page.locator('[data-chat-todos-done-toggle]').click()
      await page.locator('[data-chat-todos-done-list]').waitFor()
      assert.equal(await page.locator('[data-chat-todos-done-list] > [data-chat-todo-row]').count(), 3, "Done today caps at DONE_VISIBLE_MAX=3 until expanded")
      await page.locator('[data-chat-todos-overflow="done"]').click()
      const todayPanelTextDense = await page.locator('[data-chat-right-panel="today"]').innerText()
      const denseDoneTitles = await page.locator('[data-chat-todos-done-list] > [data-chat-todo-row] a').allInnerTexts()
      assert.equal(denseDoneTitles.length, 5)
      for (const title of denseDoneTitles) {
        assert.equal(todayPanelTextDense.includes(title.trim()), false, `left done item ${title} must never appear inside Today panel`)
      }
      const doneRowIds = await page.evaluate(() =>
        [...document.querySelectorAll('[data-chat-todos-done-list] > [data-chat-todo-row]')].map((el) =>
          el.getAttribute("data-chat-todo-row"),
        ),
      )
      assert.deepEqual(
        doneRowIds,
        ["done:item:ST-411", "done:item:ST-417", "done:item:ST-408", "done:item:ST-418", "done:item:ST-403"],
        "expanded 今天完成 must exclude reports and sort real done items newest-first",
      )
      assert.equal(await page.locator('[data-chat-todos-reports-list]').count(), 0, "auto-generated reports fold shut by default")
      const reportsToggleText = await page.locator('[data-chat-todos-reports-toggle]').innerText()
      assert.ok(reportsToggleText.includes("自动生成 12 份报告"), `expected folded report row, got: ${reportsToggleText}`)
      await page.locator('[data-chat-todos-reports-toggle]').click()
      await page.locator('[data-chat-todos-reports-list]').waitFor()

      const assertReportRowsFit = async (vpLabel) => {
        const rows = await page.evaluate(() =>
          [...document.querySelectorAll('[data-chat-todos-reports-list] > [data-chat-todo-row]')].map((el) => {
            const status = el.querySelector('[data-chat-todo-report-status]')
            const badge = el.querySelector('[data-chat-todo-project]')
            return {
              id: el.getAttribute("data-chat-todo-row"),
              hasStatus: Boolean(status),
              statusText: status?.textContent?.trim() ?? "",
              className: status?.className ?? "",
              overflow: status ? status.scrollWidth > status.clientWidth + 1 : true,
              hasProjectBadge: Boolean(badge),
            }
          }),
        )
        assert.equal(rows.length, 12, `${vpLabel}: expected 12 report rows`)
        for (const r of rows) {
          assert.equal(r.hasStatus, true, `${vpLabel}: ${r.id} missing [data-chat-todo-report-status]`)
          assert.ok(r.statusText.length > 0, `${vpLabel}: ${r.id} empty status`)
          assert.equal(r.overflow, false, `${vpLabel}: ${r.id} report status truncated: ${JSON.stringify(r)}`)
          assert.equal(r.hasProjectBadge, false, `${vpLabel}: ${r.id} must not repeat project badge`)
        }
        const availRow = rows.find((r) => r.id === "done:item:ST-401")
        const failRow = rows.find((r) => r.id === "done:item:ST-415")
        assert.equal(availRow?.statusText, "报告已生成 · 未发")
        assert.equal(failRow?.statusText, "评论发送失败")
        assert.ok(failRow?.className.includes("text-destructive"), `${vpLabel}: failed report must use destructive tone`)
      }
      await assertReportRowsFit("1440-reports")
      await page.setViewportSize({ width: 1280, height: 800 })
      await page.locator('[data-chat-todos-reports-list]').waitFor()
      await assertReportRowsFit("1280-reports")
      await page.setViewportSize({ width: 1440, height: 900 })

      await page.locator('[data-chat-todo-row="done:item:ST-401"] a').click()
      await page.locator('[data-chat-right-panel="overview"]').waitFor()
      await page.locator('[data-analysis-report-status="available"]').waitFor()
      await page.locator('[data-analysis-prepare-comment]').waitFor()

      // Close rail ("0" pref) + HTTP 500 on /api/notifications/read:
      // 1) Itemless notice opens inline Today panel, highlights target row, auto-expands older read notices, never opens legacy Sheet
      // 2) Item-linked notice stays on #/, opens item overview in right rail, and highlights item row in left pane
      {
        const pNotices = await ctx.newPage()
        pNotices.setDefaultTimeout(10_000)
        await pNotices.clock.setFixedTime(denseNow)
        pNotices.on("pageerror", (e) => errors.push(`dense-notices: ${e.message}`))
        await pNotices.addInitScript(() => {
          localStorage.setItem("steve-chat-rail", "0")
          const origScrollIntoView = Element.prototype.scrollIntoView
          window.__scrollIntoViewCalls = []
          Element.prototype.scrollIntoView = function (arg) {
            window.__scrollIntoViewCalls.push({
              target: this.hasAttribute?.("data-rail-notices")
                ? "section"
                : this.getAttribute?.("data-rail-row") || "other",
              block: typeof arg === "object" && arg ? arg.block ?? null : null,
            })
            return origScrollIntoView.apply(this, arguments)
          }
        })
        denseNotificationsOverride = [
          ...denseNotifications,
          { id: "n_older_1", kind: "archive", level: "info", text: "旧通知：归档清理已完成", item_id: null, created: denseNow - 40 * 60_000 },
          { id: "n_item_419", kind: "release", level: "fail", text: "ST-419 PR 自动评审评论发送失败", item_id: "ST-419", created: denseNow - 10 * 60_000 },
        ]
        denseMessagesOverride = [
          ...denseMessages,
          { id: "m_notice_older_1", ws: "ws_c2", author: "steve", text: "旧通知：归档清理已完成", item_id: null, created: denseNow - 40 * 60_000, meta: { notice: { kind: "archive", level: "info", ref: "n_older_1" } } },
          { id: "m_notice_missing", ws: "ws_c2", author: "steve", text: "已过期的系统摘要通知", item_id: null, created: denseNow - 25 * 60_000, meta: { notice: { kind: "archive", level: "info", ref: "n_missing" } } },
          { id: "m_notice_item_419", ws: "ws_c2", author: "steve", text: "ST-419 PR 自动评审评论发送失败", item_id: "ST-419", created: denseNow - 10 * 60_000, meta: { notice: { kind: "release", level: "fail", ref: "n_item_419" } } },
        ]
        readNoticeStatus = 500
        readNoticeCalls = 0
        await mountDense(pNotices, { preserveRailPref: true })
        await pNotices.goto(`${base}/#/`)
        await pNotices.reload()
        assert.equal(await pNotices.locator('[data-rail-notices]').count(), 0)
        const firstReadNotice = pNotices.waitForResponse(
          (res) =>
            new URL(res.url()).pathname === "/api/notifications/read"
            && res.request().method() === "POST",
        )
        await pNotices.locator('[data-notice-line="n_419"] [data-notice-open]').click()
        await pNotices.locator('[data-rail="aside"] [data-rail-notices]').waitFor()
        await pNotices.locator('[data-rail-row="notice-n_419"][data-notice-highlight="true"]').waitFor()
        assert.equal(await pNotices.locator('[data-rail="sheet"]').count(), 0, "wide screen showNotices must not open legacy Sheet")
        assert.equal(await pNotices.evaluate(() => localStorage.getItem("steve-chat-rail")), "0", "showNotices must not overwrite steve-chat-rail pref")
        assert.equal((await firstReadNotice).status(), 500, "initial readNotifications POST must receive simulated HTTP 500")
        assert.equal(await pNotices.locator('[data-rail="aside"] [data-rail-notices]').count(), 1, `requested notices must remain visible after ${NOTICE_READ_DWELL_MS}ms auto-read tick`)
        await pNotices.waitForTimeout(NOTICE_READ_DWELL_WAIT_MS)
        assert.equal(readNoticeCalls, 1, `HTTP 500 on readNotifications must not retry every ${NOTICE_READ_DWELL_MS}ms`)

        // Unmatched itemless notice: section highlights and actually runs fallback scrollIntoView inside raf1 after same-frame rerender
        await pNotices.locator('[data-rail-close]').click()
        await pNotices.evaluate(() => { window.__scrollIntoViewCalls = [] })
        await pNotices.locator('[data-notice-line="n_missing"] [data-notice-trigger]').click()
        await pNotices.locator('[data-rail="aside"] [data-rail-notices][data-notice-highlight="true"]').waitFor()
        await pNotices.waitForFunction(
          () => window.__scrollIntoViewCalls.some((c) => c.target === "section" && c.block === "start"),
        )

        // Selecting a left-pane todo clears noticesRequested so returning to Today never replays notice highlight/scroll
        await pNotices.locator('[data-chat-todos-group-toggle="idle"]').click()
        await pNotices.locator('[data-chat-todo-row="item:ST-419"]').click()
        await pNotices.locator('[data-rail="aside"] [data-chat-right-panel="overview"]').waitFor()
        await pNotices.evaluate(() => { window.__scrollIntoViewCalls = [] })
        await pNotices.locator('[data-chat-right-clear]').click()
        await pNotices.locator('[data-rail="aside"] [data-chat-right-panel="today"]').waitFor()
        await pNotices.evaluate(() => new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r))))
        assert.equal(await pNotices.locator('[data-rail="aside"] [data-rail-notices]').count(), 0, "returning to Today after selecting a todo must not replay notices section")
        assert.equal(await pNotices.locator('[data-rail="aside"] [data-notice-highlight="true"]').count(), 0)
        assert.equal(await pNotices.evaluate(() => window.__scrollIntoViewCalls.filter((c) => c.target === "section").length), 0)

        // Folded older read itemless notice: clicking notice trigger auto-expands [data-older] and highlights the matching row
        await pNotices.locator('[data-rail-close]').click()
        await pNotices.locator('[data-notice-line="n_older_1"] [data-notice-trigger]').click()
        await pNotices.locator('[data-rail="aside"] [data-rail-notices] [data-older][aria-expanded="true"]').waitFor()
        await pNotices.locator('[data-rail-row="notice-n_older_1"][data-notice-highlight="true"]').waitFor()

        // Navigating away from #/ into #/im unmounts ChatView and clears noticesRequested so IM Today rail does not replay notice highlight
        await pNotices.evaluate(() => {
          window.__scrollIntoViewCalls = []
          window.location.hash = "#/im"
        })
        await pNotices.locator('[data-rail="aside"] [data-chat-right-panel="today"]').waitFor()
        await pNotices.evaluate(() => new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r))))
        assert.equal(await pNotices.locator('[data-rail="aside"] [data-rail-notices]').count(), 0, "navigating to #/im must not leak notice highlight/section from #/")
        assert.equal(await pNotices.locator('[data-rail="aside"] [data-notice-highlight="true"]').count(), 0)
        assert.equal(await pNotices.evaluate(() => window.__scrollIntoViewCalls.filter((c) => c.target === "section").length), 0)
        await pNotices.evaluate(() => { window.location.hash = "#/" })
        await pNotices.locator('[data-notice-line="n_item_419"] [data-notice-trigger]').waitFor()

        // Item-linked notice: clicking text trigger opens ST-419 in right rail on #/ and highlights left pane row
        await pNotices.locator('[data-chat-todos-group-toggle="idle"]').click()
        await pNotices.locator('[data-notice-line="n_item_419"] [data-notice-trigger]').click()
        await pNotices.locator('[data-rail="aside"] [data-chat-right-panel="overview"]').waitFor()
        assert.ok(pNotices.url().endsWith("#/"), `clicking item notice must stay on #/, got: ${pNotices.url()}`)
        assert.equal(await pNotices.locator('[data-rail="aside"] [data-rail-notices]').count(), 0)
        assert.equal(await pNotices.locator('[data-rail="sheet"]').count(), 0)
        await pNotices.locator('[data-chat-todo-row="item:ST-419"][data-selected="true"]').waitFor()

        // Go-item button also opens ST-419 in right rail cleanly after clearing selection and closing rail
        await pNotices.locator('[data-chat-right-clear]').click()
        await pNotices.locator('[data-rail-close]').click()
        await pNotices.locator('[data-notice-line="n_item_419"] [data-notice-item="ST-419"]').click()
        await pNotices.locator('[data-rail="aside"] [data-chat-right-panel="overview"]').waitFor()
        assert.ok(pNotices.url().endsWith("#/"), `clicking item action must stay on #/, got: ${pNotices.url()}`)

        denseNotificationsOverride = null
        denseMessagesOverride = null
        readNoticeStatus = 200
        await pNotices.close()
      }

      // IM page uses unified icon-only toggle and renders ChatRightRail Today view (wide aside + mobile sheet), never legacy rail
      {
        const pIm = await ctx.newPage()
        pIm.setDefaultTimeout(10_000)
        await pIm.clock.setFixedTime(denseNow)
        pIm.on("pageerror", (e) => errors.push(`dense-im: ${e.message}`))
        await pIm.addInitScript(() => {
          localStorage.setItem("steve-chat-rail", "0")
        })
        await mountDense(pIm, { preserveRailPref: true })
        await pIm.goto(`${base}/#/im`)
        await pIm.locator('[data-rail-toggle]').waitFor()
        assert.equal((await pIm.locator('[data-rail-toggle]').innerText()).trim(), "", "IM rail toggle must be icon-only")
        assert.equal(await pIm.locator('[data-rail-toggle] [data-unread]').count(), 0, "IM rail toggle must not show legacy unread dot")
        assert.equal(await pIm.locator('[data-rail-toggle]').getAttribute("aria-label"), "今天 / 打开的那件事")
        await pIm.locator('[data-rail-toggle]').click()
        await pIm.locator('[data-rail="aside"] [data-chat-right-panel="today"]').waitFor()
        assert.equal(await pIm.locator('[data-rail-body]').count(), 0, "IM page must not render legacy RailBody")
        assert.equal(await pIm.locator('[data-rail-run]').count(), 0)
        assert.equal(await pIm.locator('[data-rail-done]').count(), 0)
        await pIm.setViewportSize({ width: 390, height: 844 })
        await pIm.locator('[data-rail-toggle]').click()
        await pIm.locator('[data-rail="sheet"] [data-chat-right-panel="today"]').waitFor()
        assert.equal(await pIm.locator('[data-rail-body]').count(), 0)
        await pIm.close()
      }

      // Hub-persisted Away summary ([data-attention-away]): done count excludes reports & >= 30m threshold enforced
      {
        const pAway = await ctx.newPage()
        pAway.setDefaultTimeout(10_000)
        await pAway.clock.setFixedTime(denseNow)
        pAway.on("pageerror", (e) => errors.push(`dense-away: ${e.message}`))
        denseSeenAt = denseNow - 10 * 3600_000
        await mountDense(pAway)
        await pAway.goto(`${base}/#/`)
        await pAway.locator('[data-attention-away]').waitFor()
        const awayText = await pAway.locator('[data-attention-away]').innerText()
        const footerCount = (await pAway.locator('[data-chat-todos-done-count]').innerText()).trim()
        assert.equal(footerCount, "5")
        assert.ok(
          awayText.includes("5 件完成") && awayText.includes("2 条新待办（1 条推断）"),
          `Away line must show done_count and inferred todos, got: ${awayText}`,
        )
        await pAway.locator('[data-attention-away-dismiss]').click()
        await pAway.locator('[data-attention-away]').waitFor({ state: "detached" })
        denseSeenAt = null
        await pAway.close()
      }
      await page.evaluate(() => {
        localStorage.removeItem("steve-chat-rail")
        localStorage.removeItem("steve-seen")
      })

      // 1120px overlay rail non-overlap as well
      await page.setViewportSize({ width: 1120, height: 800 })
      await page.evaluate(() => {
        localStorage.removeItem("steve-chat-rail")
      })
      await page.goto(`${base}/#/`)
      await page.reload()
      await page.locator('[data-rail-toggle]').click()
      await page.locator('[data-rail-overlay="true"] [data-chat-right-panel="today"]').waitFor()
      await page.locator('[data-rail-overlay="true"] [data-chat-right-today-event="ev_dense_sync_1"]').waitFor()
      await assertScheduleLayout(page, "1120-overlay-today")

      // Zero meetings & deadlines today collapses into single line "今天没有会议或到期待办"
      await page.setViewportSize({ width: 1440, height: 900 })
      denseEventsOverride = []
      await page.goto(`${base}/#/`)
      await page.reload()
      await page.locator('[data-chat-right-today-empty]').waitFor()
      const emptyScheduleText = (await page.locator('[data-chat-right-today-empty]').innerText()).trim()
      assert.equal(emptyScheduleText, "今天没有会议或到期待办", `expected single empty schedule line, got: ${emptyScheduleText}`)
      assert.equal(await page.locator('[data-chat-right-now-bar]').count(), 0, "0-meeting state must have no hourly grid or now line")
      denseEventsOverride = null

      // Item page (#/items/ST-410): truthful headline & Prepare GitHub Comment action
      await page.goto(`${base}/#/items/ST-410`)
      await page.locator('[data-state-title]').waitFor()
      const itemTitleState = await page.locator('[data-state-title]').innerText()
      assert.ok(itemTitleState.includes("评审报告已生成 · 未发到 GitHub"), `expected truthful item headline, got: ${itemTitleState}`)
      assert.equal(itemTitleState.includes("已完成"), false, `report item page must not say 已完成: ${itemTitleState}`)
      const commentDraftResponse = page.waitForResponse(
        (res) =>
          new URL(res.url()).pathname === "/api/github/analysis/ST-410/comment-draft"
          && res.request().method() === "POST",
      )
      await page.locator('[data-analysis-prepare-comment]').click()
      assert.equal((await commentDraftResponse).status(), 200, "Prepare GitHub Comment POST must succeed")
      await page.locator('[data-analysis-report-prepared]').waitFor()
      assert.deepEqual(commentDraftCalls, ["/api/github/analysis/ST-410/comment-draft"], "Prepare GitHub Comment must POST comment-draft")

      // Items list (#/items): 最近完成 count excludes reports; reports live in [data-items-group="reports"]; ST-419 stays open
      await page.goto(`${base}/#/items`)
      await page.locator('[data-items-group="done"] [data-item-row="ST-411"]').waitFor()
      await page.locator('[data-items-group="reports"] [data-item-row="ST-410"] [data-analysis-report-state="available"]').waitFor()
      assert.equal(
        (await page.locator('[data-items-group="done"] [data-items-group-count]').innerText()).trim(),
        "5",
        "最近完成 count element must equal 5 real done items",
      )
      assert.equal(await page.locator('[data-items-group="done"] [data-item-row="ST-410"]').count(), 0, "analysis report must not appear inside 最近完成 group")
      assert.equal(
        (await page.locator('[data-items-group="reports"] [data-items-group-count]').innerText()).trim(),
        "12",
        "自动生成的报告 count element must equal 12",
      )
      assert.equal(await page.locator('[data-item-row="ST-411"] [data-analysis-report-state]').count(), 0, "ordinary item must not have analysis-report badge")
      await page.locator('[data-item-row="ST-419"]').waitFor()
      assert.equal(await page.locator('[data-item-row="ST-419"] [data-analysis-report-state]').count(), 0, "open item must not show analysis-report badge")
      assert.equal(await page.locator('[data-item-row="ST-419"]').getAttribute("data-item-status"), "run", "open item must keep active dot status")

      // Board view: open ST-419 keeps running status; closed reports are excluded from Done column and counted in [data-board-reports]
      await page.locator('[data-testid="items-view-board"]').click().catch(async () => {
        await page.getByRole("tab", { name: "看板" }).click()
      })
      await page.locator('[data-items-board]').waitFor()
      const boardText = await page.locator('[data-items-board]').innerText()
      assert.ok(!boardText.includes("PR 评审 #419 acme/demo-app\n评审报告已生成"), "board open column must not show report publish status for open ST-419")
      assert.equal(boardText.includes("PR 评审 #410"), false, "closed report ST-410 must not appear in Items board cards")
      assert.equal((await page.locator('[data-board-reports="12"]').innerText()).trim(), "自动生成 12 份报告")

      // Reopened item stage (#/items/ST-419): shows active status, hides report badge & Prepare Comment
      await page.goto(`${base}/#/items/ST-419`)
      await page.locator('[data-state-title]').waitFor()
      const openStageTitle = await page.locator('[data-state-title]').innerText()
      assert.equal(openStageTitle.includes("评审报告已生成"), false, `open item stage must not say report status, got: ${openStageTitle}`)
      assert.equal(await page.locator('[data-analysis-prepare-comment]').count(), 0, "open item stage must not offer Prepare Comment")

      // Mobile 390x844: sheet opens unified Today panel & clicking notice scrolls/highlights inside sheet
      await page.setViewportSize({ width: 390, height: 844 })
      await page.goto(`${base}/#/`)
      await page.locator('[data-rail-toggle]').click()
      await page.locator('[data-rail="sheet"] [data-chat-right-panel="today"]').waitFor()
      await page.locator('[data-rail="sheet"] [data-chat-right-today-event="ev_dense_sync_1"]').waitFor()
      assert.equal(await page.locator('[data-rail="sheet"] [data-rail-done]').count(), 0, "mobile sheet must render unified Today content")
      await noHorizontalOverflow(page, "390-dense-rail")
      await page.keyboard.press("Escape")
      await page.locator('[data-rail="sheet"]').waitFor({ state: "detached" })
      await page.locator('[data-notice-line="n_419"] [data-notice-trigger]').click()
      await page.locator('[data-rail="sheet"] [data-rail-notices]').waitFor()
      await page.locator('[data-rail="sheet"] [data-rail-row="notice-n_419"][data-notice-highlight="true"]').waitFor()
      await page.goto(`${base}/#/items/ST-410`)
      await page.locator('[data-analysis-prepare-comment]').waitFor()
      await noHorizontalOverflow(page, "390-dense-item-report")
    } finally {
      await ctx.close()
    }
  }

  assert.deepEqual(errors, [])
  console.log("chat-right-rail browser verification passed")
} finally {
  await browser.close()
}
