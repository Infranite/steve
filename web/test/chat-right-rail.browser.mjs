// Browser tests for UX v2 Phase 1 C2 (Chat right rail): Open/close/persist, Overview (SubSteps, Origin,
// Outputs + PR pill, ResizeObserver-adaptive Recent actions), Changes (sticky FileHead, unified diff,
// hunk folding "另有 N 处改动 +a −b", file jump, scroll fade), Today view (timeline + now line +
// clickable Steve done markers + tomorrow merge), responsive widths (1920/1512/1280/1120 overlay/390),
// and optional light/dark comparison screenshots when STEVE_TEST_SHOTS is set.
import assert from "node:assert/strict"
import { mkdir } from "node:fs/promises"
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
  { id: "ST-201", ws: "ws_c2", no: 201, title: "退款接口限流方案", state: { kind: "active" }, cycle: 1, revision: 1, delivery_revision: 0, delivery: [], waits: ["dec_rate"], op_blockers: [], priority: "medium", star: false, archived: false, design_gate: false, project_id: "proj_ba", bot_id: "steve", source: "chat", created: NOW - 40 * 60_000, updated: NOW - 3 * 60_000, goals: 1, tags: [], plan_done: 0, plan_total: 0, detail_stamp: 0, has_branch: false },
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

function buildTranscriptEvents() {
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
  const events = [{ seq: 1, kind: "user", ts: NOW - 22 * 60_000, data: { text: "修并发拉取与重试", via: "me" } }]
  specs.forEach(([name, category, target, add, rem], idx) => {
    const isLast = idx === specs.length - 1
    events.push({
      seq: idx + 2,
      kind: "tool",
      ts: NOW - (18 - idx) * 60_000,
      data: {
        tool: {
          id: `tool_${idx + 1}`,
          origin: "harness",
          name,
          category,
          title: `${name} ${target}`,
          target,
          phase: isLast ? "running" : "succeeded",
          ...(add != null ? { diff: { added: add, removed: rem } } : {}),
          action: category === "exec" ? { type: "exec", command: target } : { type: "tool", args: { path: target } },
        },
      },
    })
  })
  return events
}

async function mountFixture(page, { theme = "light", railPref = "unset", initScript = null } = {}) {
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
    if (path === "/api/digest/todos") return json({ todos: baseTodos })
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
    await page.locator('[data-chat-right-now-line]').waitFor()
    const nowText = (await page.locator('[data-chat-right-now-line]').innerText()).trim()
    assert.ok(nowText.includes("14:20"), `expected now gutter clock 14:20, got ${nowText}`)
    assert.equal((await page.locator('[data-nav-count="items"]').innerText()).trim(), "2", "sidebar items badge matches running + idle")
    await page.locator('[data-chat-right-done-marker="done:item:ST-190"]').waitFor()
    await page.locator('[data-chat-right-tomorrow-entry="td:td_tom"]').waitFor()
    assert.equal(await page.locator('[data-chat-right-tomorrow-entry="td:td_tom"] svg').count(), 0, "open tomorrow todo must not use check icon")
    await page.evaluate(() => document.fonts.ready)

    // Verify 30vw width at 1512 (~454px) & past meeting without line-through
    const asideWidth1512 = await page.locator('[data-rail="aside"]').evaluate((el) => el.getBoundingClientRect().width)
    assert.ok(asideWidth1512 >= 445 && asideWidth1512 <= 462, `expected ~454px at 1512, got ${asideWidth1512}`)
    const pastDeco = await page.locator('[data-chat-right-today-event="ev_standup"]').evaluate((el) => getComputedStyle(el).textDecorationLine)
    assert.ok(!pastDeco.includes("line-through"), "past meeting must not strike through")
    await noHorizontalOverflow(page, "1512-today-light")
    if (shots) await page.screenshot({ path: `${shots}/1512-today-light.png` })

    // Clicking Steve's completed marker opens the completed item inside the right rail while staying on #/
    await page.locator('[data-chat-right-done-marker="done:item:ST-190"]').click()
    await page.locator('[data-chat-right-panel="overview"]').waitFor()
    assert.ok(page.url().endsWith("/#/"), "clicking done marker must stay on chat")

    // Clicking a left-rail item opens ST-205 Overview (SubSteps, Origin, PR, Adaptive actions)
    await page.locator('[data-chat-todo-row="item:ST-205"]').click()
    await page.locator('[data-chat-right-pr="218"]').waitFor()
    await page.locator('[data-chat-right-branch]').waitFor()
    assert.equal((await page.locator('[data-chat-right-branch]').innerText()).trim(), "feat/concurrent-ledger-fetch")
    await page.locator('[data-chat-right-open-changes]').waitFor()
    await page.locator('[data-chat-right-section="progress"] [data-plan]').waitFor()
    await page.locator('[data-chat-right-actions-total="16"]').waitFor()
    const originMetaText = (await page.locator('[data-chat-right-origin-meta]').innerText()).trim()
    assert.ok(originMetaText.includes("你") && /\d{2}:\d{2}/.test(originMetaText), `expected sender + time in Origin meta, got ${originMetaText}`)
    const originText = await page.locator('[data-chat-right-section="origin"]').innerText()
    assert.ok(originText.includes("渠道流水"), "Origin should show linked thread origin_msg")
    await page.locator('[data-chat-right-pr="218"] button').focus()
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

    // Back to 1512, switch to Changes tab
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
    if (shots) await page.screenshot({ path: `${shots}/1512-changes-light.png` })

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
    await page.locator('[data-chat-todo-row="item:ST-205"]').click()
    await page.locator('[data-chat-right-panel="overview"]').waitFor()
    await page.locator('[data-chat-right-clear]').click()
    await page.locator('[data-chat-right-panel="today"]').waitFor()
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
    await page.locator('[data-chat-todo-row="item:ST-205"]').click()
    await page.locator('[data-rail-overlay="true"]').waitFor()
    const centerWidthOpen = await page.locator('[data-chat-scroll]').evaluate((el) => el.getBoundingClientRect().width)
    assert.ok(Math.abs(centerWidthClosed - centerWidthOpen) <= 1, "overlay right rail must not shrink center")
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

    await page.locator('[data-chat-todo-row="item:ST-205"]').click()
    await page.locator('[data-chat-right-panel="overview"]').waitFor()
    await page.locator('[data-chat-right-pr="218"]').waitFor()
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
      await page.locator('[data-chat-todo-row="item:ST-205"]').click()
      await page.locator('[data-chat-right-panel="overview"]').waitFor()
      await page.locator('[data-chat-right-pr="218"]').waitFor()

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

  assert.deepEqual(errors, [])
  console.log("chat-right-rail browser verification passed")
} finally {
  await browser.close()
}
