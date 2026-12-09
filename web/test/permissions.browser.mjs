// Browser smoke for workspace Permissions (Ask / Auto / Full access + routine pre-authorizations + Layer 2 delegated approval):
// verifies owner-only control, discovered harnesses Auto/Full access table,
// three named routine pre-authorization switches (default ON, owner-editable, guardrail copy, visible non-folded item trace),
// mandatory risk confirmation before Full access (Cancel/Escape never writes; Confirm sends confirmed: true),
// and spec-driven unconfined harness names in both zh-CN and en.
import assert from "node:assert/strict"
import { mkdir } from "node:fs/promises"
import { itemView, snapshotViews, viewsResponse } from "./fixtures/wire-views.ts"
import { settle } from "./settle.mjs"
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright")
const browser = await chromium.launch({ headless: true, ...(process.env.PLAYWRIGHT_EXECUTABLE ? { executablePath: process.env.PLAYWRIGHT_EXECUTABLE } : {}) })
const base = process.env.STEVE_TEST_WEB || "http://127.0.0.1:5197"
const shots = process.env.STEVE_PREAUTH_SHOTS || ""
if (shots) await mkdir(shots, { recursive: true })

const DEFAULT_PREAUTH = {
  public_repo_push: true,
  plugin_repo_merge: true,
  plugin_install: true,
}

const HARNESSES = [
  { id: "claude-code", name: "Claude Code", ready: true, auto: true, auto_mode: "auto", full_access: true, full_access_mode: "bypassPermissions", nested_sandbox: true },
  { id: "codex", name: "Codex", ready: true, auto: true, auto_mode: "agent", full_access: true, full_access_mode: "agent-full-access", nested_sandbox: false },
  { id: "kimi-code", name: "Kimi Code", ready: true, auto: true, auto_mode: "yolo", full_access: true, full_access_mode: "auto", nested_sandbox: true },
  { id: "pi", name: "Pi", ready: true, auto: false, auto_mode: null, full_access: true, full_access_mode: null, nested_sandbox: true },
  { id: "opencode", name: "OpenCode", ready: true, auto: false, auto_mode: null, full_access: false, full_access_mode: null, nested_sandbox: true },
]
const UNCONFINED = ["Codex", "Custom Box"]

const errors = []

async function openWorkspace({ lang = "zh-CN", editable = true, breakerTripped = false, viewport = { width: 1280, height: 900 } } = {}) {
  const page = await browser.newPage({ locale: lang, viewport, reducedMotion: "reduce" })
  page.on("pageerror", (e) => errors.push(e.message))
  const puts = []
  const delegatedPuts = []
  let breakerResets = 0
  let state = {
    policy: { mode: "ask", preauthorized: { ...DEFAULT_PREAUTH }, revision: 0, actor: null },
    editable,
    harnesses: HARNESSES,
    unconfined_harnesses: UNCONFINED,
  }
  let delegatedState = {
    policy: {
      enabled: false,
      min_confidence_pct: 80,
      categories: { tool_call: true, question: true, action: false, stall: true, acceptance: true },
      revision: 0,
      actor: null,
    },
    editable,
    breaker: breakerTripped
      ? { tripped: true, consecutive_errors: 3, limit: 3, last_error: "gateway timeout", tripped_at: 1000 }
      : { tripped: false, consecutive_errors: 0, limit: 3, last_error: null, tripped_at: null },
    stats: { approved: 1, rejected: 0, escalated: 1, blocked_red_line: 1, errors: breakerTripped ? 3 : 0 },
    recent: [
      {
        decision_id: "dec_sample",
        item_id: "ST-1",
        category: "tool_call",
        outcome: "approved",
        choice: "allow_once",
        confidence_pct: 92,
        reason: "safe local cargo test",
        rule_code: null,
        model: "smart-model",
        created_at: 1000,
      },
    ],
  }
  await page.addInitScript((l) => localStorage.setItem("steve-lang", l), lang)
  await page.route((u) => u.pathname.startsWith("/api/"), async (route) => {
    const req = route.request(), u = new URL(req.url())
    if (u.pathname === "/api/shell") return
    if (u.pathname === "/api/permission-policy" && req.method() === "GET") {
      return route.fulfill({ status: 200, contentType: "application/json", body: JSON.stringify(state) })
    }
    if (u.pathname === "/api/permission-policy" && req.method() === "PUT") {
      const body = JSON.parse(req.postData() || "{}")
      puts.push(body)
      if (body.mode === "full_access" && !body.confirmed) {
        return route.fulfill({ status: 400, contentType: "application/json", body: JSON.stringify({ error: "confirmed required" }) })
      }
      state = {
        ...state,
        policy: {
          mode: body.mode ?? state.policy.mode,
          preauthorized: body.preauthorized ?? state.policy.preauthorized,
          revision: state.policy.revision + 1,
          actor: "owner",
        },
      }
      return route.fulfill({ status: 200, contentType: "application/json", body: JSON.stringify(state) })
    }
    if (u.pathname === "/api/permission-policy/delegated" && req.method() === "GET") {
      return route.fulfill({ status: 200, contentType: "application/json", body: JSON.stringify(delegatedState) })
    }
    if (u.pathname === "/api/permission-policy/delegated" && req.method() === "PUT") {
      const body = JSON.parse(req.postData() || "{}")
      delegatedPuts.push(body)
      delegatedState = {
        ...delegatedState,
        policy: {
          enabled: body.enabled,
          min_confidence_pct: body.min_confidence_pct,
          categories: body.categories,
          revision: delegatedState.policy.revision + 1,
          actor: "owner",
        },
      }
      return route.fulfill({ status: 200, contentType: "application/json", body: JSON.stringify(delegatedState) })
    }
    if (u.pathname === "/api/permission-policy/delegated/reset-breaker" && req.method() === "POST") {
      breakerResets += 1
      delegatedState = {
        ...delegatedState,
        breaker: { tripped: false, consecutive_errors: 0, limit: 3, last_error: null, tripped_at: null },
      }
      return route.fulfill({ status: 200, contentType: "application/json", body: JSON.stringify(delegatedState) })
    }
    return route.fulfill({ status: 200, contentType: "application/json", body: "{}" })
  })
  await page.goto(base + "/test/fixtures/settings-panes.html#/settings/permissions")
  await page.locator('[data-permission-policy]').waitFor()
  await page.locator('[data-routine-preauthorizations]').waitFor()
  await page.locator('[data-delegated-approval]').waitFor()
  return { page, puts, delegatedPuts, getBreakerResets: () => breakerResets }
}

async function openPreauthItemTimeline({ lang = "zh-CN", viewport = { width: 1280, height: 900 } } = {}) {
  const page = await browser.newPage({ locale: lang, viewport, reducedMotion: "reduce" })
  page.on("pageerror", (e) => errors.push(e.message))
  const now = Date.now()
  const ws = { id: "default", name: "Acme 研发", description: "", item_prefix: "ST", sort: 0, created: 0 }
  const bots = [
    { id: "steve", name: "Steve", role: "工作空间协调者", main: true, harness: "claude-code", model: "claude-opus-4-6", reasoning_effort: null, rules: "", persona: "", proactive: 1, accept_mode: "inherit", perm_mode: "auto", avatar: { color: "#8b7cf6" }, default_project: null, prompt: null, device: null, enabled: true, revision: 1, updated: 0, workspaces: ["default"], memories: 0 },
    { id: "bot_dev", name: "开发 Bot", role: "负责插件与公开仓交付", main: false, harness: "claude-code", model: "claude-opus-4-6", reasoning_effort: "high", rules: "", persona: "", proactive: 1, accept_mode: "inherit", perm_mode: "ask", avatar: { color: "#14b8a6" }, default_project: null, prompt: null, device: null, enabled: true, revision: 1, updated: 0, workspaces: ["default"], memories: 0 },
  ]
  const runtimes = [
    { id: "claude-code", name: "Claude Code", ok: true, version: "2.4.1", path: "/usr/local/bin/claude", models: ["claude-opus-4-6"], default_model: "claude-opus-4-6", note: "", modes: ["plan", "ask", "auto"] },
  ]
  const devices = [
    { id: "hub", name: "Studio Mac mini", node_id: "local", roles: ["Hub"], connected: true, can_configure: true, revision: 1, os: "macOS", version: "0.14.1", status: "online", max_sessions: 8, seen: now, created: 0 },
  ]
  const item = itemView({
    id: "ST-946",
    title: lang === "zh-CN" ? "发布公开插件更新并验证预授权留痕" : "Ship public plugin update with pre-authorized traces",
    state: { kind: "active" },
    bot_id: "bot_dev",
    created: now - 300_000,
    updated: now - 5_000,
    goals: 1,
    detail_stamp: 1,
  })
  const timeline = [
    { id: 1, kind: "sys", text: lang === "zh-CN" ? "已创建事项并分配给开发 Bot" : "Item created and assigned to Dev Bot", ts: now - 240_000, actor: "system" },
    { id: 2, kind: "sys", text: lang === "zh-CN" ? "工作树已就绪：steve/st-946" : "Worktree ready: steve/st-946", ts: now - 220_000, actor: "system" },
    {
      id: 3,
      kind: "preauthorized",
      text: lang === "zh-CN"
        ? "已按预授权「推公开仓分支」推送 example-org/steve-extensions 分支 steve/st-946 并开 PR #42：https://github.com/example-org/steve-extensions/pull/42"
        : "Pushed branch steve/st-946 to example-org/steve-extensions and opened PR #42 under pre-authorization (Push branch to public repository): https://github.com/example-org/steve-extensions/pull/42",
      ts: now - 160_000,
      actor: "steve:preauthorized",
    },
    { id: 4, kind: "sys", text: lang === "zh-CN" ? "CI 检查全部通过" : "All CI checks passed", ts: now - 120_000, actor: "system" },
    { id: 5, kind: "sys", text: lang === "zh-CN" ? "代码评审通过，PR #42 已就绪" : "Review approved; PR #42 is ready to merge", ts: now - 100_000, actor: "system" },
    {
      id: 6,
      kind: "preauthorized",
      text: lang === "zh-CN"
        ? "已按预授权「合并插件仓 PR」合并 example-org/steve-extensions PR #42（9f4c1a2）"
        : "Merged example-org/steve-extensions PR #42 (9f4c1a2) under pre-authorization (Merge plugin repository PR)",
      ts: now - 70_000,
      actor: "steve:preauthorized",
    },
    {
      id: 7,
      kind: "preauthorized",
      text: lang === "zh-CN"
        ? "已按预授权「从已配置商店装插件」安装插件 official-store/feishu-helper@1.4.2"
        : "Installed plugin official-store/feishu-helper@1.4.2 under pre-authorization (Install plugin from configured store)",
      ts: now - 25_000,
      actor: "steve:preauthorized",
    },
  ]

  await page.route("**/*", async (route) => {
    const req = route.request(), u = new URL(req.url()), p = u.pathname
    if (u.origin !== base) return route.abort()
    if (p === "/auth/hello") return route.fulfill({ json: { name: "steve", version: "0.14.1", api: 2, login: { token: false, oidc: false } } })
    if (!p.startsWith("/api/")) return route.continue()
    if (p === "/api/shell") return route.fulfill({ json: { version: "0.14.1", web_version: "0.14.1", owner: true, workspace: ws, workspaces: [ws], bots, allBots: bots.map((b) => ({ id: b.id, name: b.name, workspaces: b.workspaces })), projects: [], tags: [], tagUses: {}, settings: { onboard: "1" }, devices, runtimes } })
    if (p === "/api/snapshot") return route.fulfill({ json: snapshotViews({ item: [item], session: [], decision: [] }) })
    if (p === "/api/views") {
      const kind = u.searchParams.get("kind")
      return route.fulfill({ json: viewsResponse(kind === "item" ? [item] : []) })
    }
    if (p === "/api/summary") return route.fulfill({ json: { ws: "default", workspace_name: ws.name, thinking: false, hold: null } })
    if (p === "/api/devices") return route.fulfill({ json: { devices } })
    if (p === "/api/runtimes") return route.fulfill({ json: runtimes })
    if (p === "/api/nodes") return route.fulfill({ json: { nodes: [] } })
    if (p === "/api/node-harnesses") return route.fulfill({ json: { nodes: {} } })
    if (p === "/api/vitals") return route.fulfill({ json: { nodes: {} } })
    if (p === "/api/node-tags") return route.fulfill({ json: { tags: {} } })
    if (p === "/api/bot-teams") return route.fulfill({ json: { default: null, editable: true, teams: [] } })
    if (p === "/api/items/ST-946") {
      return route.fulfill({
        json: {
          id: "ST-946",
          source: ["对话", "chat"],
          cwd: "/tmp/example-plugin",
          branch: "steve/st-946",
          plan: [],
          goalsList: [{ version: 1, text: item.title, created: now - 300_000 }],
          planRounds: [],
          timeline,
          artifacts: [],
          decisions: [],
          dependents: [],
          annotations: [],
        },
      })
    }
    if (p === "/api/kb/uses") return route.fulfill({ json: { hits: [] } })
    if (p === "/api/items/ST-946/workflow") return route.fulfill({ json: { run: null } })
    if (p === "/api/items/ST-946/git") return route.fulfill({ json: { branch: "steve/st-946", dirty: false, ahead: 1, behind: 0, files: [] } })
    if (p.startsWith("/api/stats/")) {
      return route.fulfill({
        json: {
          title: item.title,
          age_ms: 300_000,
          usage: {
            total: 21600,
            input: 18400,
            output: 3200,
            cache_read: 0,
            cache_write: 0,
            hit_rate: null,
            usd: 0.08,
            reported: null,
            unpriced_tokens: 0,
            coverage: { state: "complete", total: 1, covered: 1 },
          },
          facts: {
            created: now - 300_000,
            done_at: null,
            dropped_at: null,
            agent_ms: 95_000,
            wait_ms: 0,
            turns: 4,
            decisions: 0,
            reworks: 0,
            first_pass: null,
            lead_ms: null,
          },
          by_model: [],
        },
      })
    }
    if (p === "/api/stream" || p === "/api/events") return route.fulfill({ status: 200, contentType: "text/event-stream", body: ": ok\n\n" }).catch(() => {})
    return route.fulfill({ status: 404, json: {} })
  })
  await page.addInitScript((l) => {
    localStorage.setItem("steve-lang", l)
    localStorage.setItem("steve-onboarded", "1")
  }, lang)
  await page.goto(`${base}/#/items/ST-946`)
  await page.locator("[data-timeline-preauthorized]").first().waitFor()
  return page
}

try {
  // 1. zh-CN owner flow: Ask -> Auto -> Full access (Cancel does not write, Confirm writes confirmed: true)
  {
    const { page, puts, delegatedPuts } = await openWorkspace({ lang: "zh-CN", editable: true })
    const group = page.locator('[data-choices="permission-policy"]')
    assert.equal(await group.locator('[data-choice="ask"]').getAttribute("aria-checked"), "true")

    // Discovered harnesses matrix shows Auto & Full access capabilities (including Kimi Code and Pi) and outside-sandbox tag
    const table = page.locator("[data-permission-harnesses]")
    await table.waitFor()
    assert.equal(await table.locator('[data-permission-harness="claude-code"] [data-harness-auto]').getAttribute("data-harness-auto"), "yes")
    assert.equal(await table.locator('[data-permission-harness="kimi-code"] [data-harness-auto]').getAttribute("data-harness-auto"), "yes")
    assert.equal(await table.locator('[data-permission-harness="kimi-code"] [data-harness-full-access]').getAttribute("data-harness-full-access"), "yes")
    assert.equal(await table.locator('[data-permission-harness="pi"] [data-harness-auto]').getAttribute("data-harness-auto"), "no")
    assert.equal(await table.locator('[data-permission-harness="pi"] [data-harness-full-access]').getAttribute("data-harness-full-access"), "yes")
    assert.equal(await table.locator('[data-permission-harness="opencode"] [data-harness-auto]').getAttribute("data-harness-auto"), "no")
    assert.equal(await table.locator('[data-permission-harness="opencode"] [data-harness-full-access]').getAttribute("data-harness-full-access"), "no")
    assert.equal(await table.locator('[data-permission-harness="codex"] [data-outside-sandbox]').count(), 1)

    // Routine pre-authorizations: all 3 named switches default ON, guardrail states credentials/sandbox/permissions still ask
    const preauthBox = page.locator("[data-routine-preauthorizations]")
    assert.equal(await preauthBox.getAttribute("data-routine-preauthorizations"), "3/3")
    for (const cls of ["public_repo_push", "plugin_repo_merge", "plugin_install"]) {
      assert.equal(await page.locator(`[data-preauth-switch="${cls}"]`).isChecked(), true, `${cls} defaults ON`)
    }
    const guardrailText = await page.locator("[data-preauth-guardrail]").innerText()
    assert.match(guardrailText, /凭据/)
    assert.match(guardrailText, /沙箱/)
    assert.match(guardrailText, /权限/)

    if (shots) {
      await settle(page)
      await preauthBox.scrollIntoViewIfNeeded()
      await page.screenshot({ path: `${shots}/settings-preauth-1280.png`, fullPage: false })
    }

    // Toggle plugin_repo_merge OFF -> sends PUT { preauthorized, revision: 0 } and badge becomes 2/3
    await page.locator('[data-preauth-switch="plugin_repo_merge"]').click()
    await page.waitForFunction(() => document.querySelector("[data-routine-preauthorizations]")?.getAttribute("data-routine-preauthorizations") === "2/3")
    assert.deepEqual(puts[0], {
      preauthorized: { public_repo_push: true, plugin_repo_merge: false, plugin_install: true },
      revision: 0,
    })

    if (shots) {
      await settle(page)
      await preauthBox.scrollIntoViewIfNeeded()
      await page.screenshot({ path: `${shots}/settings-preauth-toggled-1280.png`, fullPage: false })
    }

    // Toggle back ON -> revision 1
    await page.locator('[data-preauth-switch="plugin_repo_merge"]').click()
    await page.waitForFunction(() => document.querySelector("[data-routine-preauthorizations]")?.getAttribute("data-routine-preauthorizations") === "3/3")
    assert.deepEqual(puts[1], {
      preauthorized: { public_repo_push: true, plugin_repo_merge: true, plugin_install: true },
      revision: 1,
    })

    // Honest Layer 2 copy & default `action: false`
    const delegatedBox = page.locator('[data-delegated-approval]')
    assert.doesNotMatch(await group.innerText(), /\byolo\b/i)
    assert.doesNotMatch(await delegatedBox.innerText(), /\byolo\b/i)
    assert.equal(await page.locator('[data-delegated-category="action"]').isChecked(), false)
    assert.match(await delegatedBox.innerText(), /永不自动批准/)
    assert.match(await delegatedBox.innerText(), /结构化只读\/搜索/)

    // Switch Ask -> Auto directly without confirmation dialog
    await group.locator('[data-choice="auto"]').click()
    await page.waitForFunction(() => document.querySelector('[data-permission-policy]')?.getAttribute('data-permission-policy') === 'auto')
    assert.deepEqual(puts[2], { mode: "auto", revision: 2 })

    // Layer 2 Delegated approval: enable toggle, toggle acceptance category, change confidence threshold
    await page.locator('[data-delegated-toggle]').click()
    await page.waitForFunction(() => document.querySelector('[data-delegated-approval]')?.getAttribute('data-delegated-approval') === 'enabled')
    assert.equal(delegatedPuts[0].enabled, true)

    await page.locator('[data-delegated-category="acceptance"]').click()
    await page.waitForFunction(() => document.querySelector('[data-delegated-category="acceptance"]')?.checked === false)
    assert.equal(delegatedPuts[1].categories.acceptance, false)

    await page.locator('[data-delegated-threshold]').click()
    await page.getByRole("option", { name: "90%" }).click()
    await page.waitForFunction(() => (document.querySelector('[data-delegated-threshold]')?.textContent || "").includes("90%"))
    assert.equal(delegatedPuts[2].min_confidence_pct, 90)

    // Click Full access -> risk dialog MUST appear and NO PUT sent yet
    await group.locator('[data-choice="full_access"]').click()
    const dlg = page.locator("[data-full-access-confirm]")
    await dlg.waitFor()
    assert.equal(puts.length, 3, "clicking full_access must not PUT before confirmation")

    // Verify all 4 risk points and deterministic spec-driven unconfined harness names
    const risksText = await dlg.locator("[data-full-access-risks]").innerText()
    assert.match(risksText, /不再询问任何命令/)
    assert.match(risksText, /网络/)
    assert.match(risksText, /Steve 的沙箱/)
    const outsideBullet = await dlg.locator("[data-full-access-outside-sandbox]").innerText()
    assert.match(outsideBullet, /Codex/)
    assert.match(outsideBullet, /Custom Box/)

    // Cancel leaves mode at auto and sends no PUT
    await dlg.locator("button", { hasText: "取消" }).click()
    await dlg.waitFor({ state: "hidden" })
    assert.equal(puts.length, 3, "cancelling full_access confirmation must not PUT")
    assert.equal(await page.locator('[data-permission-policy]').getAttribute("data-permission-policy"), "auto")

    // Confirm sends PUT with confirmed: true and updates mode to full_access
    await group.locator('[data-choice="full_access"]').click()
    await dlg.waitFor()
    await dlg.locator("button", { hasText: "确认切换到完全放开" }).click()
    await dlg.waitFor({ state: "hidden" })
    await page.waitForFunction(() => document.querySelector('[data-permission-policy]')?.getAttribute('data-permission-policy') === 'full_access')
    assert.deepEqual(puts[3], { mode: "full_access", revision: 3, confirmed: true })

    // Toggling a routine pre-authorization switch while in full_access succeeds without re-confirming full_access
    await page.locator('[data-preauth-switch="plugin_install"]').click()
    await page.waitForFunction(() => document.querySelector("[data-routine-preauthorizations]")?.getAttribute("data-routine-preauthorizations") === "2/3")
    assert.deepEqual(puts[4], {
      preauthorized: { public_repo_push: true, plugin_repo_merge: true, plugin_install: false },
      revision: 4,
    })
    await page.close()
  }

  // 2. en locale: verify English routine pre-authorization copy + risk confirmation copy
  {
    const { page, puts } = await openWorkspace({ lang: "en", editable: true })
    const preauthText = await page.locator("[data-routine-preauthorizations]").innerText()
    assert.match(preauthText, /Pre-authorized routine actions/)
    assert.match(preauthText, /3\/3 enabled/)
    assert.match(preauthText, /Push branch to public repository/)
    assert.match(preauthText, /Merge plugin repository PR/)
    assert.match(preauthText, /Install plugin from configured store/)
    assert.match(await page.locator("[data-preauth-guardrail]").innerText(), /credentials, sandbox boundaries, or permissions/i)
    const group = page.locator('[data-choices="permission-policy"]')
    await group.locator('[data-choice="full_access"]').click()
    const dlg = page.locator("[data-full-access-confirm]")
    await dlg.waitFor()
    const risksText = await dlg.locator("[data-full-access-risks]").innerText()
    assert.match(risksText, /no longer ask/i)
    assert.match(risksText, /network/i)
    assert.match(risksText, /Steve's sandbox/i)
    assert.match(risksText, /Codex/)
    assert.match(risksText, /Custom Box/)
    assert.doesNotMatch(risksText, /\byolo\b/i)
    await page.keyboard.press("Escape")
    await dlg.waitFor({ state: "hidden" })
    assert.equal(puts.length, 0, "Escape dismisses without PUT")
    await page.close()
  }

  // 3. Tripped breaker reset and non-owner disabled controls
  {
    const { page, getBreakerResets } = await openWorkspace({ lang: "zh-CN", editable: true, breakerTripped: true })
    await page.locator('[data-delegated-breaker="tripped"]').waitFor()
    await page.locator('[data-delegated-reset-breaker]').click()
    await page.locator('[data-delegated-breaker="tripped"]').waitFor({ state: "hidden" })
    assert.equal(getBreakerResets(), 1)
    await page.close()
  }
  {
    const { page, puts, delegatedPuts } = await openWorkspace({ lang: "zh-CN", editable: false })
    const autoBtn = page.locator('[data-choices="permission-policy"] [data-choice="auto"]')
    assert.equal(await autoBtn.isDisabled(), true, "non-owner control is disabled")
    for (const cls of ["public_repo_push", "plugin_repo_merge", "plugin_install"]) {
      assert.equal(await page.locator(`[data-preauth-switch="${cls}"]`).isDisabled(), true, `non-owner ${cls} switch is disabled`)
    }
    assert.equal(await page.locator('[data-delegated-toggle]').isDisabled(), true, "non-owner delegated toggle is disabled")
    assert.equal(puts.length, 0)
    assert.equal(delegatedPuts.length, 0)
    await page.close()
  }

  // 4. DelegatedApprovalPanel ignores `decision`, refreshes once on `delegated_approval_policy`,
  //    refreshes when tab becomes visible after cooldown, and refetches on remount (`staleTimeMs: 0`).
  {
    const PERMISSIONS_CLOCK_START_MS = Date.UTC(2030, 0, 1, 12, 0, 0)
    // Exceeds DELEGATED_POLICY_DEBOUNCE_MS (400ms) so any unintended debounced refetch would fire.
    const DELEGATED_DEBOUNCE_FLUSH_MS = 550
    // Exceeds VISIBLE_REFETCH_COOLDOWN_MS (30_000ms) so the visibility transition passes cooldown.
    const VISIBLE_REFETCH_COOLDOWN_ADVANCE_MS = 31_000

    let delegatedGets = 0
    const page = await browser.newPage({ locale: "zh-CN", viewport: { width: 1280, height: 900 }, reducedMotion: "reduce" })
    page.on("pageerror", (e) => errors.push(e.message))
    await page.clock.install({ time: PERMISSIONS_CLOCK_START_MS })
    await page.addInitScript(() => localStorage.setItem("steve-lang", "zh-CN"))
    await page.route((u) => u.pathname.startsWith("/api/"), async (route) => {
      const req = route.request(), u = new URL(req.url())
      if (u.pathname === "/api/shell") return
      if (u.pathname === "/api/permission-policy") return route.fulfill({ status: 200, contentType: "application/json", body: JSON.stringify({ policy: { mode: "ask", preauthorized: { public_repo_push: true, plugin_repo_merge: true, plugin_install: true }, revision: 0, actor: null }, editable: true, harnesses: [], unconfined_harnesses: ["Codex"] }) })
      if (u.pathname === "/api/permission-policy/delegated") {
        delegatedGets += 1
        return route.fulfill({ status: 200, contentType: "application/json", body: JSON.stringify({ policy: { enabled: false, min_confidence_pct: 80, categories: { tool_call: true, question: true, action: false, stall: true, acceptance: true }, revision: 0, actor: null }, editable: true, breaker: { tripped: false, consecutive_errors: 0, limit: 3, last_error: null, tripped_at: null }, stats: { approved: 0, rejected: 0, escalated: 0, blocked_red_line: 0, errors: 0 }, recent: [] }) })
      }
      return route.fulfill({ status: 200, contentType: "application/json", body: "{}" })
    })
    await page.goto(base + "/test/fixtures/settings-panes.html#/settings/permissions")
    await page.locator('[data-delegated-approval]').waitFor()
    await page.clock.runFor(50)
    delegatedGets = 0

    await page.evaluate(() => {
      window.dispatchEvent(new CustomEvent("fixture-hub-event", { detail: { type: "decision", id: "dec_1" } }))
    })
    await page.clock.runFor(DELEGATED_DEBOUNCE_FLUSH_MS)
    assert.equal(delegatedGets, 0, `DelegatedApprovalPanel must ignore data-plane decision events, got ${delegatedGets}`)

    const [delegatedRefresh] = await Promise.all([
      page.waitForResponse((r) => new URL(r.url()).pathname === "/api/permission-policy/delegated"),
      (async () => {
        await page.evaluate(() => {
          window.dispatchEvent(new CustomEvent("fixture-hub-event", { detail: { type: "delegated_approval_policy" } }))
        })
        await page.clock.runFor(DELEGATED_DEBOUNCE_FLUSH_MS)
      })(),
    ])
    assert.equal(delegatedRefresh.status(), 200)
    await page.clock.runFor(50)
    assert.equal(delegatedGets, 1, `DelegatedApprovalPanel must refresh once on delegated_approval_policy, got ${delegatedGets}`)

    delegatedGets = 0
    await page.clock.fastForward(VISIBLE_REFETCH_COOLDOWN_ADVANCE_MS)
    const [visibleRefresh] = await Promise.all([
      page.waitForResponse((r) => new URL(r.url()).pathname === "/api/permission-policy/delegated"),
      page.evaluate(() => {
        Object.defineProperty(document, "visibilityState", { value: "hidden", configurable: true })
        document.dispatchEvent(new Event("visibilitychange"))
        Object.defineProperty(document, "visibilityState", { value: "visible", configurable: true })
        document.dispatchEvent(new Event("visibilitychange"))
      }),
    ])
    assert.equal(visibleRefresh.status(), 200)
    await page.clock.runFor(50)
    assert.equal(delegatedGets, 1, `DelegatedApprovalPanel must refresh once when tab becomes visible, got ${delegatedGets}`)

    delegatedGets = 0
    await page.evaluate(() => { location.hash = "#/settings/look" })
    await page.locator('[data-delegated-approval]').waitFor({ state: "detached" })
    const [remountRefresh] = await Promise.all([
      page.waitForResponse((r) => new URL(r.url()).pathname === "/api/permission-policy/delegated"),
      page.evaluate(() => { location.hash = "#/settings/permissions" }),
    ])
    assert.equal(remountRefresh.status(), 200)
    await page.locator('[data-delegated-approval]').waitFor()
    await page.clock.runFor(50)
    assert.equal(delegatedGets, 1, `DelegatedApprovalPanel must refetch on remount (staleTimeMs: 0), got ${delegatedGets}`)
    await page.close()
  }

  // 5. Visible, non-folded pre-authorized traces on item timeline (zh-CN and en)
  for (const lang of ["zh-CN", "en"]) {
    const page = await openPreauthItemTimeline({ lang, viewport: { width: 1280, height: 900 } })
    const rows = page.locator("[data-timeline-preauthorized]")
    assert.equal(await rows.count(), 3, `${lang}: all 3 pre-authorized traces render visibly without folding`)
    const expectedActor = lang === "zh-CN" ? "预授权" : "Pre-authorized"
    for (let idx = 0; idx < 3; idx++) {
      assert.equal(await rows.nth(idx).isVisible(), true, `${lang}: trace #${idx + 1} is immediately visible`)
      assert.equal((await rows.nth(idx).locator("[data-timeline-actor]").innerText()).trim(), expectedActor)
    }
    const allText = await rows.allInnerTexts()
    assert.match(allText[0], /PR #42/)
    assert.match(allText[1], /9f4c1a2/)
    assert.match(allText[2], /feishu-helper@1\.4\.2/)
    if (shots && lang === "zh-CN") {
      await settle(page)
      await page.screenshot({ path: `${shots}/item-preauth-trace-1280.png`, fullPage: false })
    }
    await page.close()
  }

  // 6. Optional 390px mobile screenshots when STEVE_PREAUTH_SHOTS is set
  if (shots) {
    const { page } = await openWorkspace({ lang: "zh-CN", editable: true, viewport: { width: 390, height: 844 } })
    const preauthBox = page.locator("[data-routine-preauthorizations]")
    await settle(page)
    await preauthBox.scrollIntoViewIfNeeded()
    await page.screenshot({ path: `${shots}/settings-preauth-390.png`, fullPage: false })
    await page.locator('[data-preauth-switch="plugin_repo_merge"]').click()
    await page.waitForFunction(() => document.querySelector("[data-routine-preauthorizations]")?.getAttribute("data-routine-preauthorizations") === "2/3")
    await settle(page)
    await preauthBox.scrollIntoViewIfNeeded()
    await page.screenshot({ path: `${shots}/settings-preauth-toggled-390.png`, fullPage: false })
    await page.close()

    const itemPage = await openPreauthItemTimeline({ lang: "zh-CN", viewport: { width: 390, height: 844 } })
    await settle(itemPage)
    await itemPage.screenshot({ path: `${shots}/item-preauth-trace-390.png`, fullPage: false })
    await itemPage.close()
  }
  assert.deepEqual(errors, [])
  console.log("permissions browser: ok")
} finally {
  await browser.close()
}
