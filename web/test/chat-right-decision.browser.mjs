// Browser verification for #1211: Chat right rail renders open decisions (standalone, session-bound,
// and item-bound) through the shared DecisionCard, exposes a deep link to scroll and highlight the card on
// #/inbox without losing pending tab state or false-reporting settled state while loading, and fits
// 1440 / 1066 / 390 light/dark without overflow.
import assert from "node:assert/strict"
import { mkdirSync } from "node:fs"
import {
  botsFixture,
  chanApproveContextFixture,
  createDecisionHarnessState,
  handoffContextFixture,
  itemDetailFixture,
  NOW,
  projectsFixture,
  TZ,
  workspaceFixture,
  WS_ID,
} from "./fixtures/chat-right-decision-data.ts"
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright")
const browser = await chromium.launch({
  headless: true,
  ...(process.env.PLAYWRIGHT_EXECUTABLE ? { executablePath: process.env.PLAYWRIGHT_EXECUTABLE } : {}),
})
const base = process.env.STEVE_TEST_WEB || "http://127.0.0.1:5197"
const shots = process.env.STEVE_TEST_SHOTS || ""
if (shots) mkdirSync(shots, { recursive: true })

async function mountApp(
  page,
  state,
  { theme = "light", lang = "zh-CN", beforeSnapshot = null, snapshotStatus = null, omitDecisions = null } = {},
) {
  await page.addInitScript(({ theme, lang }) => {
    localStorage.setItem("steve-lang", lang)
    localStorage.setItem("steve-onboarded", "1")
    localStorage.setItem("steve-theme", theme)
    localStorage.removeItem("steve-chat-rail")
  }, { theme, lang })

  const omitSet = omitDecisions ? new Set(omitDecisions) : null
  const filterDecisionViews = (res) => {
    if (!omitSet || !res?.views?.decisions) return res
    const decisions = Object.fromEntries(
      Object.entries(res.views.decisions).filter(([id]) => !omitSet.has(id)),
    )
    return { ...res, views: { ...res.views, decisions } }
  }

  await page.route((u) => u.pathname === "/auth/hello" || u.pathname.startsWith("/api/"), async (route) => {
    const req = route.request()
    const u = new URL(req.url())
    const p = u.pathname
    const json = (v, status = 200, headers = {}) =>
      route.fulfill({ status, headers, contentType: "application/json", body: JSON.stringify(v) }).catch(() => {})

    if (p === "/auth/hello") return json({ name: "steve", api: 2, version: "0.4.12", login: { token: false, oidc: false } })
    if (p === "/api/shell") {
      return json({
        version: "0.4.12",
        web_version: "0.4.12",
        owner: true,
        update: null,
        workspace: workspaceFixture,
        workspaces: [workspaceFixture],
        bots: botsFixture,
        allBots: botsFixture.map((b) => ({ id: b.id, name: b.name, workspaces: [WS_ID] })),
        projects: projectsFixture,
        tags: [],
        tagUses: {},
        settings: { theme, onboard: "done" },
        devices: [],
        runtimes: [],
        notifications: [],
        notifySeen: 0,
      })
    }
    if (p === "/api/snapshot") {
      if (beforeSnapshot) await beforeSnapshot()
      if (snapshotStatus) return json({ error: "fixture" }, snapshotStatus)
      return json(filterDecisionViews(state.snapshot()))
    }
    if (p === "/api/views") {
      const kind = u.searchParams.get("kind") ?? ""
      const ids = (u.searchParams.get("ids") ?? "").split(",").filter(Boolean)
      return json(filterDecisionViews(state.views(kind, ids)))
    }
    if (p === "/api/views/page") {
      const kind = u.searchParams.get("kind")
      const status = u.searchParams.get("status")
      if (kind === "decision" && status === "settled") return json(state.settledPage())
      return json({ rev: state.getRev(), views: [], next: null })
    }
    if (p.startsWith("/api/decisions/") && req.method() === "POST") {
      const id = decodeURIComponent(p.slice("/api/decisions/".length))
      const body = req.postDataJSON() ?? {}
      const settled = state.answer(id, body)
      if (!settled) return json({ error: "not found" }, 404)
      return json(settled.answer, 200, { "x-steve-rev": String(settled.rev) })
    }
    if (p === "/api/chan-messages/cm_in_handoff/context") {
      return json(handoffContextFixture(state.decisions.find((d) => d.id === "dc_handoff")?.draft ?? ""))
    }
    if (p === "/api/chan-messages/cm_out_approve/context") {
      return json(chanApproveContextFixture(state.decisions.find((d) => d.id === "dc_chan_app")?.draft ?? ""))
    }
    if (/^\/api\/chan-messages\/[^/]+\/open-url$/.test(p)) {
      return json({ url: "https://applink.feishu.cn/client/message/open?id=om_demo_1", provider: "feishu" })
    }
    if (p === "/api/stream") return
    if (p === "/api/me") return json({ user: { id: "u1", name: "林远", email: "linyuan@example.test", role: "owner" }, version: "0.4.12", web_version: "0.4.12" })
    if (p === "/api/people/me/avatar") return route.fulfill({ status: 404, body: "" }).catch(() => {})
    if (p === "/api/plugins/themes") return json({ themes: [] })
    if (p === "/api/summary") return json({ ws: WS_ID, workspace_name: workspaceFixture.name, thinking: false, hold: null })
    if (p === "/api/notifications") return json([])
    if (p === "/api/conversations/channels") return json({ channels: [] })
    if (p === "/api/conversations") return json({ conversations: [], has_more: false, next_offset: null, total: 0 })
    if (p === "/api/calendar/sources") return json([])
    if (p === "/api/calendar/events") {
      return json({
        range: { from: "2026-12-07", to: "2026-12-08", tz: TZ, from_ms: NOW - 6 * 3600_000, to_ms: NOW + 30 * 3600_000 },
        events: [],
        calendars: [],
      })
    }
    if (p === "/api/digest/bot") return json({ schedule_id: "sched_digest", digest_state: { state: "running" } })
    if (p === "/api/me/attention/since") {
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
    if (p === "/api/me/attention/seen" && req.method() === "PUT") return json({ seen_at: NOW })
    if (p === "/api/digest/todos") return json({ todos: [] })
    if (p === "/api/settings/models") {
      return json({
        steve: { bot_id: "steve", name: "Steve", harness: "claude", model: "claude-opus-4", bot_effort: null, runs_on: "claude", models: ["claude-opus-4"], effort: null, note: null, model_note: null },
        harnesses: [],
        max: 3,
        purposes: [],
        agents: [],
      })
    }
    if (/^\/api\/sessions\/[^/]+\/events$/.test(p)) return json({ events: [], next: null })
    if (/^\/api\/sessions\/[^/]+\/queued$/.test(p)) return json([])
    if (/^\/api\/items\/ST-\d+$/.test(p)) {
      const id = p.split("/").pop() ?? ""
      return json(itemDetailFixture(id, state.decisions))
    }
    if (/^\/api\/items\/[^/]+\/git$/.test(p)) {
      return json({ status: "no_branch", branch: null, base: null, worktree: null, head: null, dirty: false, dirty_files: 0, merged: false, commits: [], total_commits: 0, omitted_commits: 0, files: [], total_files: 0, omitted_files: 0, total_added: 0, total_removed: 0, truncated: false })
    }
    return json({}, 404)
  })
}

async function assertRightRailFits(page, label) {
  await page.waitForFunction(() => {
    const card = document.querySelector('[data-chat-right-decision] [data-decision-id]')
    if (!card) return false
    const wrap = card.closest('.ui-dcc, .steve-ap, [data-slot="card"]') ?? card
    return Number(getComputedStyle(wrap).opacity) === 1
  })
  const result = await page.evaluate(() => {
    const docOverflow = document.documentElement.scrollWidth > window.innerWidth + 1
    const pane =
      document.querySelector('[data-chat-right-panel="overview"]') ??
      document.querySelector('[data-rail="sheet"]') ??
      document.querySelector('[data-rail="aside"]')
    const paneRect = pane?.getBoundingClientRect()
    const paneOverflow = pane ? pane.scrollWidth > pane.clientWidth + 1 : false
    const railCard = document.querySelector('[data-chat-right-decision] [data-decision-id]')
    const buttons = railCard ? [...railCard.querySelectorAll('button, a, [role="option"]')] : []
    const clipped = []
    if (paneRect) {
      for (const el of buttons) {
        const r = el.getBoundingClientRect()
        if (r.width === 0 || r.height === 0) continue
        if (r.right > paneRect.right + 1 || r.left < paneRect.left - 1) {
          clipped.push({ text: (el.textContent || "").trim().slice(0, 32), left: r.left, right: r.right, paneLeft: paneRect.left, paneRight: paneRect.right })
        }
      }
    }
    return { docOverflow, paneOverflow, clipped }
  })
  assert.equal(result.docOverflow, false, `${label}: document horizontal overflow`)
  assert.equal(result.paneOverflow, false, `${label}: right panel horizontal overflow`)
  assert.deepEqual(result.clipped, [], `${label}: clipped decision card controls`)
}

async function closeMobileSheetIfOpen(page) {
  const sheet = page.locator('[data-rail="sheet"]')
  if ((await sheet.count()) === 0) return
  await sheet.locator('[data-chat-right-clear]').click()
  await page.keyboard.press("Escape")
  await sheet.waitFor({ state: "detached" })
}

async function ensureDecisionRowVisible(page, id) {
  await page.locator('[data-chat-todos-group="decide"]').waitFor()
  const row = page.locator(`[data-chat-todo-row="decision:${id}"]`)
  if ((await row.count()) === 0) {
    const overflow = page.locator('[data-chat-todos-overflow="decide"]')
    if ((await overflow.count()) > 0) await overflow.click()
  }
  await row.waitFor()
}

async function openDecisionRow(page, id, width) {
  if (width < 1024) {
    await closeMobileSheetIfOpen(page)
    await page.setViewportSize({ width: 1280, height: 844 })
    await ensureDecisionRowVisible(page, id)
    await page.locator(`[data-chat-todo-row="decision:${id}"] a`).click()
    await page.locator(`[data-chat-right-decision] [data-decision-id="${id}"]`).waitFor()
    await page.setViewportSize({ width, height: 844 })
    await page.waitForFunction(
      (targetId) => Boolean(document.querySelector(`[data-rail="sheet"] [data-chat-right-decision] [data-decision-id="${targetId}"]`)) || Boolean(document.querySelector('[data-rail-toggle]')),
      id,
    )
    if ((await page.locator('[data-rail="sheet"]').count()) === 0) {
      await page.locator("[data-rail-toggle]").click()
    }
    await page.locator(`[data-rail="sheet"] [data-chat-right-decision] [data-decision-id="${id}"]`).waitFor()
    return
  }
  await ensureDecisionRowVisible(page, id)
  await page.locator(`[data-chat-todo-row="decision:${id}"] a`).click()
  await page.locator(`[data-chat-right-decision] [data-decision-id="${id}"]`).waitFor()
}

async function assertInboxScrolledAndFocused(page, id, label) {
  const card = page
    .locator(
      `[data-inbox-decision="${id}"][data-decision-focused="true"], [data-done-decision-id="${id}"][data-decision-focused="true"]`,
    )
    .first()
  await card.waitFor()
  await page.waitForFunction((targetId) => {
    const el =
      document.querySelector(`[data-inbox-decision="${targetId}"][data-decision-focused="true"]`) ??
      document.querySelector(`[data-done-decision-id="${targetId}"][data-decision-focused="true"]`)
    if (!el) return false
    const rect = el.getBoundingClientRect()
    return rect.top >= -4 && rect.top < window.innerHeight && rect.bottom > 0
  }, id)
  const navActiveCount = await page
    .locator('[data-nav="inbox"][aria-current="page"], [data-tab="inbox"][aria-current="page"]')
    .count()
  assert.ok(navActiveCount >= 1, `${label}: sidebar/tab inbox item must be current`)
}

const errors = []

try {
  /* ── 1. End-to-end channel-reply, session-bound, & item approval flows ── */
  {
    const state = createDecisionHarnessState()
    const ctx = await browser.newContext({
      viewport: { width: 1440, height: 900 },
      colorScheme: "light",
      reducedMotion: "reduce",
      locale: "zh-CN",
      timezoneId: TZ,
    })
    const page = await ctx.newPage()
    page.setDefaultTimeout(12_000)
    await page.clock.setFixedTime(NOW)
    page.on("pageerror", (e) => errors.push(`flow: ${e.message}`))
    await mountApp(page, state, { theme: "light" })

    await page.goto(`${base}/#/`)
    await ensureDecisionRowVisible(page, "dc_handoff")
    await page.locator('[data-chat-todo-row="decision:dc_session"]').waitFor()
    await page.locator('[data-chat-todo-row="decision:dc_approve"]').waitFor()

    // 1a. Open channel-reply handoff decision from left rail 「待我决定」
    await openDecisionRow(page, "dc_handoff", 1440)
    const handoffCard = page.locator('[data-chat-right-decision] [data-decision-id="dc_handoff"]')
    await handoffCard.locator("[data-handoff-preview]").waitFor()
    await handoffCard.locator("[data-card-source]").waitFor()
    await page.waitForFunction(() =>
      Boolean(
        document
          .querySelector('[data-chat-right-decision] [data-decision-id="dc_handoff"] [data-card-source] [data-reply-text]')
          ?.textContent?.includes("我这边 17:45 锁窗口"),
      ),
    )
    await handoffCard.locator('[data-original-collapsed="true"]').waitFor()
    await handoffCard.locator("[data-original-toggle]").waitFor()
    const collapsedBox = await handoffCard.locator("[data-original-body]").boundingBox()
    assert.ok(collapsedBox && collapsedBox.height <= 140, `collapsed original height=${collapsedBox?.height}`)
    await handoffCard.locator("[data-card-draft]").waitFor()
    await handoffCard.locator("[data-card-context]").waitFor()
    await handoffCard.locator("[data-reply-history]").waitFor()
    await handoffCard.locator("[data-open-in-steve]").waitFor()
    await handoffCard.locator("[data-open-in-app]").waitFor()
    for (const opt of ["send_draft", "verbatim", "to_item", "done"]) {
      await handoffCard.locator(`[data-option="${opt}"]`).waitFor()
    }
    await handoffCard.locator('[data-option-words="instruct"]').waitFor()

    // Expand then collapse long original message inside panel
    await handoffCard.locator("[data-original-toggle]").click()
    assert.equal(await handoffCard.locator('[data-original-collapsed="true"]').count(), 0, "expanded original message removes collapsed marker")
    const expandedBox = await handoffCard.locator("[data-original-body]").boundingBox()
    assert.ok(
      expandedBox && collapsedBox && expandedBox.height > collapsedBox.height + 80,
      `expanded height (${expandedBox?.height}) should exceed collapsed (${collapsedBox?.height})`,
    )
    await handoffCard.locator("[data-original-toggle]").click()
    await handoffCard.locator('[data-original-collapsed="true"]').waitFor()

    // Header has quiet link to #/inbox?focus=dc_handoff and no duplicate open-detail button
    assert.equal(await page.locator("[data-chat-right-open-inbox]").getAttribute("href"), "#/inbox?focus=dc_handoff")
    assert.equal(await page.locator("[data-chat-right-open-detail]").count(), 0)
    await assertRightRailFits(page, "dc_handoff-1440-light")

    // 1b. Pre-pollute #/inbox state (done tab & approve filter chip), then jump via panel link
    await page.goto(`${base}/#/inbox`)
    await page.locator('[data-inbox-decision="dc_handoff"]').waitFor()
    await page.locator('[data-seg="done"]').click()
    await page.goto(`${base}/#/`)
    await openDecisionRow(page, "dc_handoff", 1440)
    await page.locator("[data-chat-right-open-inbox]").click()
    assert.ok(page.url().includes("#/inbox?focus=dc_handoff"), `expected inbox focus url, got ${page.url()}`)
    await assertInboxScrolledAndFocused(page, "dc_handoff", "deep-link-from-done-tab")

    // Reset type filter chip ("审批") before deep-link jump -> auto-resets to "all"
    await page.locator('[data-seg="审批"]').click()
    await page.goto(`${base}/#/`)
    await openDecisionRow(page, "dc_handoff", 1440)
    await page.locator("[data-chat-right-open-inbox]").click()
    await assertInboxScrolledAndFocused(page, "dc_handoff", "deep-link-from-type-filter")

    // 1c. Must-Fix #2: Answering a deep-linked decision directly on #/inbox?focus=dc_handoff stays on pending tab
    await page.locator('[data-inbox-decision="dc_handoff"] [data-option="send_draft"]').click()
    await page.waitForFunction(() => !document.querySelector('[data-inbox-decision="dc_handoff"]'))
    await page.waitForTimeout(200)
    assert.equal(state.decideCalls.at(-1)?.id, "dc_handoff")
    assert.equal(state.decideCalls.at(-1)?.choice, "send_draft")
    const pendingPressed = await page.locator('[data-seg="pending"]').evaluate(
      (el) => el.getAttribute("aria-pressed") === "true" || el.hasAttribute("data-pressed") || el.getAttribute("aria-selected") === "true",
    )
    assert.equal(pendingPressed, true, "answering focused decision on inbox must stay on pending tab")
    await page.locator('[data-inbox-decision="dc_approve"]').waitFor()
    assert.equal(await page.locator("[data-done-row]").count(), 0, "must not switch to done tab after answering focused decision")

    // Return to #/ and confirm dc_handoff also left the left-rail 「待我决定」 group
    await page.goto(`${base}/#/`)
    await page.locator('[data-chat-todo-row="decision:dc_approve"]').waitFor()
    assert.equal(await page.locator('[data-chat-todo-row="decision:dc_handoff"]').count(), 0)

    // 1d. Must-Fix #3: Session-bound decision without an item shows distinct inbox link vs session detail button
    await openDecisionRow(page, "dc_session", 1440)
    assert.equal(await page.locator("[data-chat-right-open-inbox]").getAttribute("href"), "#/inbox?focus=dc_session")
    await page.locator("[data-chat-right-open-detail]").waitFor()
    await assertRightRailFits(page, "dc_session-1440-light")
    await page.locator("[data-chat-right-open-detail]").click()
    await page.waitForFunction(() => location.hash === "#/sessions/sess_302")

    // 2a. Open item-bound approval decision ST-301 / dc_approve from left rail 「待我决定」
    await page.goto(`${base}/#/`)
    await openDecisionRow(page, "dc_approve", 1440)
    const approveCard = page.locator('[data-chat-right-decision] [data-decision-id="dc_approve"]')
    await approveCard.locator("[data-approve]").waitFor()
    await approveCard.locator("[data-reject]").waitFor()
    await approveCard.locator("[data-reject-reason]").waitFor()
    assert.equal(await page.locator("[data-chat-right-open-inbox]").getAttribute("href"), "#/inbox?focus=dc_approve")
    await page.locator("[data-chat-right-open-detail]").waitFor()
    await assertRightRailFits(page, "dc_approve-1440-light")

    // Deep link to #/inbox?focus=dc_approve
    await page.locator("[data-chat-right-open-inbox]").click()
    assert.ok(page.url().includes("#/inbox?focus=dc_approve"), `expected approval focus url, got ${page.url()}`)
    await assertInboxScrolledAndFocused(page, "dc_approve", "deep-link-approval")

    // 2b. Approve dc_approve inside the right panel -> left-rail row leaves, panel shows settled banner & opens #/inbox Done tab
    await page.goto(`${base}/#/`)
    await openDecisionRow(page, "dc_approve", 1440)
    await page.locator('[data-chat-right-decision] [data-decision-id="dc_approve"] [data-approve]').click()
    await page.waitForFunction(() => !document.querySelector('[data-chat-todo-row="decision:dc_approve"]'))
    assert.equal(state.decideCalls.at(-1)?.id, "dc_approve")
    assert.equal(state.decideCalls.at(-1)?.choice, "yes")
    await page.locator('[data-chat-right-decision-settled="dc_approve"]').waitFor()
    assert.equal(await page.locator('[data-chat-right-decision] [data-decision-id="dc_approve"]').count(), 0)

    // Clicking settled link jumps straight to #/inbox Done tab with [data-done-decision-id] (not [data-decision-id]) highlighted
    await page.locator('[data-chat-right-decision-settled="dc_approve"] a').click()
    await assertInboxScrolledAndFocused(page, "dc_approve", "deep-link-settled-approval")
    assert.equal(await page.locator("[data-done-row] [data-decision-id]").count(), 0, "done rows must not carry pending data-decision-id")

    await ctx.close()
  }

  /* ── 2. Must-Fix #1: Reload with persisted decision target shows no false "已处理" while loading or missing ── */
  for (const storedTarget of [
    { key: "decision:dc_handoff", entityKind: "decision", entityId: "dc_handoff", itemId: null, sessionId: null, tab: "overview" },
    { key: "decision:dc_approve", entityKind: "decision", entityId: "dc_approve", itemId: "ST-301", sessionId: null, tab: "overview" },
  ]) {
    const state = createDecisionHarnessState()
    let releaseSnapshot
    let markIntercepted
    const snapshotIntercepted = new Promise((resolve) => {
      markIntercepted = resolve
    })
    let snapshotCalls = 0
    const beforeSnapshot = () => {
      snapshotCalls++
      if (snapshotCalls === 1) {
        markIntercepted()
        return new Promise((resolve) => {
          releaseSnapshot = resolve
        })
      }
      return undefined
    }
    const ctx = await browser.newContext({
      viewport: { width: 1440, height: 900 },
      colorScheme: "light",
      reducedMotion: "reduce",
      locale: "zh-CN",
      timezoneId: TZ,
    })
    const page = await ctx.newPage()
    page.setDefaultTimeout(12_000)
    await page.clock.setFixedTime(NOW)
    page.on("pageerror", (e) => errors.push(`reload-${storedTarget.entityId}: ${e.message}`))
    await mountApp(page, state, {
      theme: "light",
      beforeSnapshot,
    })
    await page.addInitScript(
      ({ wsId, target, savedAt }) => {
        sessionStorage.setItem(`steve-chat-right-selection:${wsId}`, JSON.stringify({ savedAt, target }))
        window.__everSawSettled = false
        const watch = () => {
          if (document.querySelector("[data-chat-right-decision-settled]")) window.__everSawSettled = true
        }
        const obs = new MutationObserver(watch)
        obs.observe(document, { childList: true, subtree: true })
      },
      { wsId: WS_ID, target: storedTarget, savedAt: NOW },
    )

    await page.goto(`${base}/#/`)
    await snapshotIntercepted
    await page.waitForTimeout(150)
    assert.equal(
      await page.locator("[data-chat-right-decision-settled]").count(),
      0,
      `loading persisted ${storedTarget.entityId} must never show false settled banner before snapshot`,
    )
    assert.equal(await page.evaluate(() => Boolean(window.__everSawSettled)), false)
    assert.ok(releaseSnapshot, "snapshot gate must have intercepted initial load")
    releaseSnapshot()
    await page.locator(`[data-chat-right-decision] [data-decision-id="${storedTarget.entityId}"]`).waitFor()
    assert.equal(await page.locator("[data-chat-right-decision-settled]").count(), 0)
    assert.equal(await page.evaluate(() => Boolean(window.__everSawSettled)), false)
    await ctx.close()
  }

  /* 2b. Mounted rail with missing decisionView (undefined) must never infer "已处理" */
  {
    const state = createDecisionHarnessState()
    const ctx = await browser.newContext({
      viewport: { width: 1440, height: 900 },
      colorScheme: "light",
      reducedMotion: "reduce",
      locale: "zh-CN",
      timezoneId: TZ,
    })
    const page = await ctx.newPage()
    page.setDefaultTimeout(12_000)
    await page.clock.setFixedTime(NOW)
    page.on("pageerror", (e) => errors.push(`missing-view: ${e.message}`))
    await mountApp(page, state, {
      theme: "light",
      omitDecisions: ["dc_approve"],
    })
    const storedTarget = {
      key: "decision:dc_approve",
      entityKind: "decision",
      entityId: "dc_approve",
      itemId: "ST-301",
      sessionId: null,
      tab: "overview",
    }
    await page.addInitScript(
      ({ wsId, target, savedAt }) => {
        sessionStorage.setItem(`steve-chat-right-selection:${wsId}`, JSON.stringify({ savedAt, target }))
      },
      { wsId: WS_ID, target: storedTarget, savedAt: NOW },
    )
    await page.goto(`${base}/#/`)
    await page.locator('[data-chat-right-panel="overview"] [data-chat-right-summary]').waitFor()
    assert.equal(await page.locator("[data-chat-right-decision-settled]").count(), 0)
    await ctx.close()
  }

  /* ── 3. Responsive layout + light/dark screenshot comparison across 1440 / 1066 / 390 ── */
  const viewports = [
    { name: "1440", width: 1440, height: 900 },
    { name: "1066", width: 1066, height: 820 },
    { name: "390", width: 390, height: 844 },
  ]
  for (const theme of ["light", "dark"]) {
    const state = createDecisionHarnessState()
    const ctx = await browser.newContext({
      viewport: { width: 1440, height: 900 },
      colorScheme: theme,
      reducedMotion: "reduce",
      locale: "zh-CN",
      timezoneId: TZ,
    })
    const page = await ctx.newPage()
    page.setDefaultTimeout(12_000)
    await page.clock.setFixedTime(NOW)
    page.on("pageerror", (e) => errors.push(`responsive-${theme}: ${e.message}`))
    await mountApp(page, state, { theme })

    for (const vp of viewports) {
      await closeMobileSheetIfOpen(page)
      await page.setViewportSize({ width: vp.width, height: vp.height })
      await page.goto(`${base}/#/`)
      await page.evaluate(() => {
        sessionStorage.clear()
        localStorage.removeItem("steve-chat-rail")
      })
      await page.goto(`${base}/#/`)
      await page.evaluate(() => document.fonts.ready)

      // Channel reply handoff card in right rail
      await openDecisionRow(page, "dc_handoff", vp.width)
      await page.locator('[data-chat-right-decision] [data-decision-id="dc_handoff"] [data-open-in-steve]').waitFor()
      await assertRightRailFits(page, `channel-reply-${vp.name}-${theme}`)
      if (shots) await page.screenshot({ path: `${shots}/channel-reply-rail-${vp.name}-${theme}.png`, animations: "disabled" })

      // Item approval card in right rail
      await openDecisionRow(page, "dc_approve", vp.width)
      await page.locator('[data-chat-right-decision] [data-decision-id="dc_approve"] [data-approve]').waitFor()
      await assertRightRailFits(page, `approval-${vp.name}-${theme}`)
      if (shots) await page.screenshot({ path: `${shots}/approval-rail-${vp.name}-${theme}.png`, animations: "disabled" })

      if (vp.name === "1440" || vp.name === "390") {
        await openDecisionRow(page, "dc_chan_app", vp.width)
        await page.locator('[data-chat-right-decision] [data-decision-id="dc_chan_app"] [data-channel-links]').waitFor()
        await assertRightRailFits(page, `chan-approval-${vp.name}-${theme}`)
        if (shots) await page.screenshot({ path: `${shots}/chan-approval-rail-${vp.name}-${theme}.png`, animations: "disabled" })

        await page.goto(`${base}/#/inbox?focus=dc_handoff`)
        await assertInboxScrolledAndFocused(page, "dc_handoff", `inbox-handoff-${vp.name}-${theme}`)
        if (shots) await page.screenshot({ path: `${shots}/inbox-channel-reply-${vp.name}-${theme}.png`, animations: "disabled" })

        await page.goto(`${base}/#/inbox?focus=dc_approve`)
        await assertInboxScrolledAndFocused(page, "dc_approve", `inbox-approval-${vp.name}-${theme}`)
        if (shots) await page.screenshot({ path: `${shots}/inbox-approval-${vp.name}-${theme}.png`, animations: "disabled" })
      }
    }

    await ctx.close()
  }

  assert.deepEqual(errors, [], `unexpected page errors: ${errors.join("; ")}`)
} finally {
  await browser.close()
}
