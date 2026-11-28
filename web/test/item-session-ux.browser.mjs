// Verifies the redesigned Item <-> Session UX (#680):
// - Muse live mascot stage on ItemView and single-mascot header on SessionView (zero duplicate mascots)
// - Quiet collapsed summary rail expanding into resizable multi-tab workbench (Plan, Workflow, Git, Outputs, Deps)
// - Confirmation dialogs for all state-changing actions (pause, resume, drop, done, new_cycle):
//   cancel / Escape leaves state untouched with 0 requests; confirm dispatches exact request
// - Explicit closed-item "开新一轮" composer for unarchived done/fail items (NOT dropped/archived)
// - Virtualized long worklog + Item <-> Session round-trip scroll restore + desktop/mobile × light/dark
import assert from "node:assert/strict"
import { mkdir } from "node:fs/promises"
import { itemView, sessionView, snapshotViews, viewsResponse } from "./fixtures/wire-views.ts"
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
    ["ST-42", itemView({ id: "ST-42", title: "重构导出任务的异步队列与重试退避", state: { kind: "active" }, bot_id: "dev", deps: ["ST-40"], created: now - 3600_000, updated: now, goals: 2, detail_stamp: 2, has_branch: true })],
    ["ST-45", itemView({ id: "ST-45", title: "切换前端导出监控大盘数据源", state: { kind: "active" }, waits: ["prerequisite"], deps: ["ST-42"], bot_id: "qa", created: now - 1800_000, updated: now, goals: 1, detail_stamp: 1 })],
    ["ST-WF", itemView({ id: "ST-WF", title: "并行编排导出模块改造与独立终审", state: { kind: "active" }, bot_id: "steve", created: now - 1800_000, updated: now, goals: 1, detail_stamp: 1, has_branch: true })],
    ["ST-DONE", itemView({ id: "ST-DONE", title: "已完成：补齐异步队列监控指标", state: { kind: "closed", outcome: "finished", by: "owner" }, bot_id: "dev", created: now - 7200_000, updated: now - 600_000, goals: 1, detail_stamp: 1 })],
    ["ST-FAIL", itemView({ id: "ST-FAIL", title: "失败结束：压测环境连接超时", state: { kind: "closed", outcome: "failed", by: "rule" }, bot_id: "dev", created: now - 7200_000, updated: now - 500_000, goals: 1, detail_stamp: 1 })],
    ["ST-DROP", itemView({ id: "ST-DROP", title: "已放弃：旧版轮询兼容方案", state: { kind: "closed", outcome: "cancelled", by: "owner" }, bot_id: "dev", created: now - 7200_000, updated: now - 400_000, goals: 1, detail_stamp: 1 })],
    ["ST-ARCH", itemView({ id: "ST-ARCH", title: "已归档：第一期脚本原型", state: { kind: "closed", outcome: "finished", by: "owner" }, archived: true, bot_id: "dev", created: now - 9600_000, updated: now - 300_000, goals: 1, detail_stamp: 1 })],
  ])

  const sessions = [
    sessionView({ id: "ses_1", ws: "default", item_id: "ST-42", no: 1, bot_id: "dev", title: "拆分异步队列契约与初版重试", harness: "claude-code", model: "claude-opus-4-6", device_id: "hub", node_id: "local", status: "ended", readonly: false, cwd: "/workspace/acme-export", source: "Steve", created: now - 3000_000, updated: now - 1200_000 }),
    sessionView({ id: "ses_2", ws: "default", item_id: "ST-42", no: 2, bot_id: "dev", title: "补齐超时结构化日志并跑回归测试", harness: "claude-code", model: "claude-opus-4-6", device_id: "hub", node_id: "local", status: "running", readonly: false, cwd: "/workspace/acme-export", source: "Steve", created: now - 900_000, updated: now }),
  ]

  // 60+ non-folding timeline rows on ST-42 to verify VirtualList windowing (> 40 threshold) & scroll restore
  const longTimeline = [
    { id: 1, ts: now - 3500_000, actor: "steve", kind: "sys", text: "建立事项并派发给开发 Bot", session_id: null },
    { id: 2, ts: now - 3000_000, actor: "dev", kind: "sess", text: "ses_1", session_id: "ses_1" },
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
    base: "main",
    worktree: "/workspace/acme-export",
    dirty_files: 1,
    truncated: false,
    commits: [
      { hash: "a1b2c3d4e5f67890", abbrev: "a1b2c3d", subject: "fix(queue): guard reentrant cancel retry counter", body: null, author: "dev", at: now - 180_000 },
      { hash: "9876543210fedcba", abbrev: "9876543", subject: "feat(queue): add bounded exponential backoff worker", body: null, author: "dev", at: now - 900_000 },
    ],
    files: [
      {
        path: "src/worker.rs",
        status: "modified",
        added: 18,
        removed: 4,
        binary: false,
        patch: "@@ -10,4 +10,7 @@\n-let delay = 500;\n+const MAX_RETRY_MS: u64 = 30_000;\n+let delay = compute_backoff(attempt, MAX_RETRY_MS);\n emit_retry_metric(attempt, delay);",
      },
      {
        path: "src/queue_test.rs",
        status: "added",
        added: 42,
        removed: 0,
        binary: false,
        patch: "@@ -0,0 +1,3 @@\n+#[test]\n+fn retries_stop_on_cancel() {}\n",
      },
    ],
  }

  const wfActive = {
    run: {
      id: "wf_run_1",
      item_id: "ST-WF",
      cycle: 1,
      status: "running",
      pause_reason: null,
      active_script_version: 2,
      run_revision: 4,
      cycle_attempts_used: 3,
      cycle_attempts_limit: 8,
      review_gate: { status: "blocked", reason: { code: "missing_review" } },
      calls: [
        { id: "c_impl", key: "impl", is_review: false, status: "completed", title: "实现异步队列", prompt_preview: "实现有界退避与结构化日志", active_attempt: 1, created_at: now - 600_000, updated_at: now - 300_000 },
        { id: "c_test", key: "test", is_review: false, status: "dispatched", title: "边界压力测试", prompt_preview: "验证 1000 并发导出取消语义", active_attempt: 2, created_at: now - 300_000, updated_at: now },
        { id: "c_rev", key: "review", is_review: true, status: "queued", title: "独立终审门禁", prompt_preview: "由复核 Bot 独立审查 diff", active_attempt: 0, created_at: now - 100_000, updated_at: now },
      ],
      attempts: [
        { call_id: "c_impl", attempt: 1, child_item_id: "ST-42", bot_id: "dev", harness: "claude-code", model: "claude-opus-4-6", status: "completed", error_code: null, error_message: null, created_at: now - 600_000, settled_at: now - 300_000 },
        { call_id: "c_test", attempt: 1, child_item_id: "ST-45", bot_id: "qa", harness: "codex", model: "gpt-5.4", status: "failed", error_code: "timeout", error_message: "首次压测超时，调整连接池重试", created_at: now - 280_000, settled_at: now - 180_000 },
        { call_id: "c_test", attempt: 2, child_item_id: "ST-45", bot_id: "qa", harness: "codex", model: "gpt-5.4", status: "dispatched", error_code: null, error_message: null, created_at: now - 170_000, settled_at: null },
      ],
    },
  }

  return { rev: 1, items, sessions, longTimeline, gitReady, wfActive }
}

async function mountRoute(page, state, calls, theme = "light") {
  await page.addInitScript((t) => {
    localStorage.setItem("steve-lang", "zh-CN")
    localStorage.setItem("steve-onboarded", "1")
    localStorage.setItem("steve-theme", t)
  }, theme)

  await page.route("**/*", async (route) => {
    const req = route.request(), u = new URL(req.url()), p = u.pathname
    if (u.origin !== base) return route.abort()
    if (p === "/auth/hello") return route.fulfill({ json: { name: "steve", version: "0.14.1", api: 2, login: { token: false, oidc: false } } })
    if (!p.startsWith("/api/")) return route.continue()
    if (p === "/api/shell") return route.fulfill({ json: { version: "0.14.1", web_version: "0.14.1", owner: true, workspace: ws, workspaces: [ws], bots, allBots: bots.map((b) => ({ id: b.id, name: b.name, workspaces: b.workspaces })), projects: [], tags: [], tagUses: {}, settings: { onboard: "1" }, devices, runtimes } })
    if (p === "/api/snapshot") return route.fulfill({ json: snapshotViews({ item: [...state.items.values()], session: state.sessions, decision: [] }, { rev: state.rev }) })
    if (p === "/api/views") {
      const kind = u.searchParams.get("kind")
      const idsParam = u.searchParams.get("ids")
      const wanted = idsParam ? new Set(idsParam.split(",")) : null
      const baseList = kind === "item" ? [...state.items.values()] : kind === "session" ? state.sessions : []
      const list = wanted ? baseList.filter((x) => wanted.has(x.id)) : baseList
      return route.fulfill({ json: viewsResponse(list, state.rev) })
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

    const wfMatch = /^\/api\/items\/([^/]+)\/workflow$/.exec(p)
    if (wfMatch) {
      const id = decodeURIComponent(wfMatch[1])
      return route.fulfill({ json: id === "ST-WF" ? state.wfActive : { run: null } })
    }

    const gitMatch = /^\/api\/items\/([^/]+)\/git$/.exec(p)
    if (gitMatch) {
      const id = decodeURIComponent(gitMatch[1])
      return route.fulfill({ json: id === "ST-42" || id === "ST-WF" ? state.gitReady : { status: "no_workspace", branch: null, base: null, worktree: null, dirty_files: 0, commits: [], files: [], truncated: false } })
    }

    const itemMatch = /^\/api\/items\/([^/]+)$/.exec(p)
    if (itemMatch) {
      const id = decodeURIComponent(itemMatch[1])
      const v = state.items.get(id)
      if (v) {
        return route.fulfill({
          json: {
            id,
            source: ["对话", "chat"],
            cwd: "/workspace/acme-export",
            branch: id === "ST-42" || id === "ST-WF" ? "feat/export-async-queue" : null,
            plan: id === "ST-42"
              ? [
                  { step: "拆出有界异步队列与重试退避常量", done: true },
                  { step: "修复取消重入计数并补结构化日志", done: true },
                  { step: "跑完边界并发回归与性能核对", done: false },
                ]
              : [],
            goalsList: [{ version: 1, text: v.title, created: now - 3600_000 }],
            planRounds: [],
            timeline: id === "ST-42" ? state.longTimeline : [{ id: 1, ts: now - 600_000, actor: "steve", kind: "sys", text: "建立事项", session_id: null }],
            artifacts: id === "ST-42"
              ? [{ id: "art_report", kind: "报告", title: "导出队列压测摘要.md", location: "docs/export-bench.md", created: now - 120_000, delivery_id: null }]
              : [],
            decisions: [],
            dependents: id === "ST-42" ? ["ST-45"] : [],
            annotations: [],
          },
        })
      }
    }

    if (p.startsWith("/api/sessions/") && p.endsWith("/events")) {
      return route.fulfill({
        json: {
          events: [
            { seq: 1, kind: "user", ts: now - 600_000, data: { text: "按复核意见补齐超时结构化日志，并修复重入取消时的重试计数。", via: "me" } },
            { seq: 2, kind: "text", ts: now - 400_000, data: { role: "answer", text: "已补齐 `MAX_RETRY_MS` 退避常量与取消守卫，并新增 `retries_stop_on_cancel` 回归测试，全部通过。" } },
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
    page.on("pageerror", (e) => errors.push(`desktop-light: ${e.message}`))
    await mountRoute(page, state, calls, "light")

    await page.goto(`${base}/#/items/ST-42`)
    await page.locator('[data-muse-stage="item"]').waitFor()
    await page.locator('[data-summary-rail]').waitFor()
    await noOverflow(page, "item desktop light")
    if (shots) { await settle(page); await page.screenshot({ path: `${shots}/item-running-desktop-light.png` }) }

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

    // Done confirmation: Cancel -> 0 calls; Confirm -> executes finish (tested on ST-WF)
    await page.goto(`${base}/#/items/ST-WF`)
    await page.locator('[data-workbench-workflow="wf_run_1"]').waitFor()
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

    // Expand Git workbench tab, inspect diff + commits + closable diff tab + quote ref
    await page.goto(`${base}/#/items/ST-42`)
    await page.locator('[data-summary-rail]').waitFor()
    await page.locator('[data-workbench-launch="git"]').click()
    await page.locator('[data-workbench-git="ready"]').waitFor()
    await page.locator('[data-git-file="src/worker.rs"]').waitFor()
    if (shots) { await settle(page); await page.screenshot({ path: `${shots}/item-workbench-git-desktop-light.png` }) }
    await page.locator('[data-git-file="src/worker.rs"] [data-git-open-tab]').click()
    await page.locator('[data-diff-tab="src/worker.rs"]').waitFor()
    await page.locator('[data-diff-tab="src/worker.rs"] button').click()
    await page.locator('[data-composer-ref]').waitFor()
    await page.evaluate(() => (document.activeElement)?.blur?.())
    await page.keyboard.press("Escape")
    await page.locator('[data-diff-tab="src/worker.rs"]').waitFor({ state: "detached" })
    await page.locator('[data-workbench-collapse]').click()
    await page.locator('[data-summary-rail]').waitFor()

    // Scroll long virtualized worklog -> jump into Session -> verify SINGLE live mascot -> return & restore scroll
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
    assert.equal(await page.locator('[data-muse-mascot="session"]').count(), 1, "SessionView renders exactly ONE live mascot header")
    assert.equal(await page.locator('[data-transcript] [data-muse-mascot]').count(), 0, "Transcript renders ZERO duplicate mascots")
    assert.equal(await page.locator('[data-session-panel-body] .bg-card, [data-session-panel-body] .shadow-\\[var\\(--lift\\)\\]').count(), 0, "SessionPanel keeps zero cards")
    await noOverflow(page, "session desktop light")
    if (shots) { await settle(page); await page.screenshot({ path: `${shots}/session-desktop-light.png` }) }

    // Sibling session pill switch & workbench expand
    await page.locator('[data-sibling-session="ses_1"]').click()
    await page.waitForFunction(() => location.hash === "#/sessions/ses_1")
    await page.locator('[data-sibling-session="ses_2"]').click()
    await page.waitForFunction(() => location.hash === "#/sessions/ses_2")
    await page.locator('[data-session-rail-tab="git"]').click()
    await page.locator('[data-workbench="session"]').waitFor()
    await page.locator('[data-workbench-collapse]').click()

    // Return to ST-42 via breadcrumb and verify scroll position restored
    await page.locator('[data-back]').click()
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

    // Mobile properties bottom sheet (not buried at bottom)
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

    // Mobile SessionView: single live mascot & zero overflow
    await page.goto(`${base}/#/sessions/ses_2`)
    await page.locator('[data-session-muse-header]').waitFor()
    assert.equal(await page.locator('[data-muse-mascot="session"]').count(), 1)
    assert.equal(await page.locator('[data-transcript] [data-muse-mascot]').count(), 0)
    await noOverflow(page, `session mobile ${theme}`)
    if (shots && theme === "light") { await settle(page); await page.screenshot({ path: `${shots}/session-mobile-light.png` }) }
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
