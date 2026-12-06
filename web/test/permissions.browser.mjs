// Browser smoke for three-level workspace Permissions (Ask / Auto / Full access):
// verifies owner-only control, discovered harnesses Auto/Full access table,
// mandatory risk confirmation before Full access (Cancel/Escape never writes; Confirm sends confirmed: true),
// and spec-driven unconfined harness names in both zh-CN and en.
import assert from "node:assert/strict"
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright")
const browser = await chromium.launch({ headless: true, ...(process.env.PLAYWRIGHT_EXECUTABLE ? { executablePath: process.env.PLAYWRIGHT_EXECUTABLE } : {}) })
const base = process.env.STEVE_TEST_WEB || "http://127.0.0.1:5197"

const HARNESSES = [
  { id: "claude-code", name: "Claude Code", ready: true, auto: true, auto_mode: "auto", full_access: true, full_access_mode: "bypassPermissions", nested_sandbox: true },
  { id: "codex", name: "Codex", ready: true, auto: true, auto_mode: "agent", full_access: true, full_access_mode: "agent-full-access", nested_sandbox: false },
  { id: "kimi-code", name: "Kimi Code", ready: true, auto: true, auto_mode: "yolo", full_access: true, full_access_mode: "auto", nested_sandbox: true },
  { id: "pi", name: "Pi", ready: true, auto: false, auto_mode: null, full_access: true, full_access_mode: null, nested_sandbox: true },
  { id: "opencode", name: "OpenCode", ready: true, auto: false, auto_mode: null, full_access: false, full_access_mode: null, nested_sandbox: true },
]
const UNCONFINED = ["Codex", "Custom Box"]

const errors = []

async function openWorkspace({ lang = "zh-CN", editable = true, breakerTripped = false } = {}) {
  const page = await browser.newPage({ locale: lang, viewport: { width: 1280, height: 900 }, reducedMotion: "reduce" })
  page.on("pageerror", (e) => errors.push(e.message))
  const puts = []
  const delegatedPuts = []
  let breakerResets = 0
  let state = {
    policy: { mode: "ask", revision: 0, actor: null },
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
      state = { ...state, policy: { mode: body.mode, revision: state.policy.revision + 1, actor: "owner" } }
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
  await page.waitForFunction((l) => document.documentElement.lang === l, lang)
  await page.locator('[data-permission-policy]').waitFor()
  await page.locator('[data-delegated-approval]').waitFor()
  return { page, puts, delegatedPuts, getBreakerResets: () => breakerResets }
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
    assert.deepEqual(puts, [{ mode: "auto", revision: 0 }])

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
    assert.equal(puts.length, 1, "clicking full_access must not PUT before confirmation")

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
    assert.equal(puts.length, 1, "cancelling full_access confirmation must not PUT")
    assert.equal(await page.locator('[data-permission-policy]').getAttribute("data-permission-policy"), "auto")

    // Confirm sends PUT with confirmed: true and updates mode to full_access
    await group.locator('[data-choice="full_access"]').click()
    await dlg.waitFor()
    await dlg.locator("button", { hasText: "确认切换到完全放开" }).click()
    await dlg.waitFor({ state: "hidden" })
    await page.waitForFunction(() => document.querySelector('[data-permission-policy]')?.getAttribute('data-permission-policy') === 'full_access')
    assert.deepEqual(puts[1], { mode: "full_access", revision: 1, confirmed: true })
    await page.close()
  }

  // 2. en locale: verify English risk confirmation copy and spec-driven names
  {
    const { page, puts } = await openWorkspace({ lang: "en", editable: true })
    const group = page.locator('[data-choices="permission-policy"]')
    await group.locator('[data-choice="full_access"]').click()
    const dlg = page.locator("[data-full-access-confirm]")
    await dlg.waitFor()
    await dlg.locator("[data-full-access-risks]").filter({ hasText: /no longer ask/i }).waitFor()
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
      if (u.pathname === "/api/permission-policy") return route.fulfill({ status: 200, contentType: "application/json", body: JSON.stringify({ policy: { mode: "ask", revision: 0, actor: null }, editable: true, harnesses: [], unconfined_harnesses: ["Codex"] }) })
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

  assert.deepEqual(errors, [])
  console.log("permissions browser: ok")
} finally {
  await browser.close()
}
