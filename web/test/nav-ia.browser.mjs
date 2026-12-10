// Browser smoke for Phase 1 A1 sidebar IA: 4 groups (15 items), collapsed icon rail (hairlines, numeric badges,
// reload persistence), combined Workspace + Hub Place menu (Mac app hides Hub without requiring shell.chrome.hub),
// standalone Settings footer row + ⌘, (hidden in Mac app), Account menu (roles, inline theme, shortcuts, Web/Hub
// versions, owner-only update indicator), ⌘B editable-field guard, Chat highlight on #/c/... and #/im,
// RunningNowPill on Items (desktop + mobile), Signals as Automation 4th tab, canonical routes and the unknown-route fallback, mobile More
// regrouping, and Stats nav usage (7d / 30d / all). Runs against synthetic API fixtures only.
import assert from "node:assert/strict"
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright")
const browser = await chromium.launch({ headless: true, ...(process.env.PLAYWRIGHT_EXECUTABLE ? { executablePath: process.env.PLAYWRIGHT_EXECUTABLE } : {}) })
const base = process.env.STEVE_TEST_WEB || "http://127.0.0.1:5197"

const TZ = "Asia/Shanghai"
const at = (d, h = 0, m = 0) => Date.UTC(2026, 10, d, h - 8, m)
const NOW = at(18, 10, 12)
const pad = (n) => String(n).padStart(2, "0")
const local = (ms) => { const d = new Date(ms + 8 * 3_600_000); return `${d.getUTCFullYear()}-${pad(d.getUTCMonth() + 1)}-${pad(d.getUTCDate())} ${pad(d.getUTCHours())}:${pad(d.getUTCMinutes())}` }

const ws = { id: "ws_1", name: "Sample space", description: "", item_prefix: "ST", sort: 0, created: 0, role: "owner" }
const wsMember = { ...ws, role: "member" }
const steveBot = { id: "steve", name: "Steve", role: "Assistant", main: true, harness: "codex", model: null, rules: "", persona: "", proactive: 1, accept_mode: "manual", perm_mode: "ask", avatar: {}, default_project: null, prompt: null, device: null, enabled: true, revision: 1, updated: 0, workspaces: ["ws_1"] }
const decisions = [
  { id: "dec_1", ws: "ws_1", kind: "approve", subject_type: "item", subject_id: "ST-1", item_id: "ST-1", session_id: null, question: { kind: "raw", text: "Approve deploy?" }, draft: "", options: [], status: "open", result: null, requested_by: "steve", created: NOW - 60_000, resolved: null, undo_until: null, space_id: null, tier: "decide", folded: null, revision: 1 },
  { id: "dec_2", ws: "ws_1", kind: "ask", subject_type: "item", subject_id: "ST-2", item_id: "ST-2", session_id: null, question: { kind: "raw", text: "Which target?" }, draft: "", options: [], status: "open", result: null, requested_by: "steve", created: NOW - 120_000, resolved: null, undo_until: null, space_id: null, tier: "decide", folded: null, revision: 1 },
  { id: "dec_3", ws: "ws_1", kind: "propose", subject_type: "party_merge", subject_id: "mp_1", item_id: null, session_id: null, question: { kind: "key", template: { code: "party_merge", handle: "alex.work@example.test", into_name: "Alex", reason: { code: "external_handle_match", name: "Alex" }, from: { party_id: "ct_alex_from", name: "Alex", email: "alex.work@example.test" }, into: { party_id: "ct_alex_me", name: "Alex", org: "Acme", email: "alex@acme.example" } } }, draft: "", options: ["merge", "not_same"], status: "open", result: null, requested_by: "steve", created: NOW - 180_000, resolved: null, undo_until: null, space_id: null, tier: "folded", folded: "low_priority", revision: 1 },
]
const chatItems = [
  { id: "ST-1", ws: "ws_1", no: 1, title: "Deploy check", state: { kind: "active" }, waits: ["decision"], op_blockers: [], snooze: null, bot_id: "steve", source: "chat", created: NOW - 60_000, updated: NOW - 60_000, goals: 1, archived: false, project_id: null, priority: "medium", due: null, starred: false, tags: [], accept_mode: "manual", design_gate: false, progress: "运行中", plan_done: 1, plan_total: 2, parent: null, sessions: [], queued: 0 },
  { id: "ST-3", ws: "ws_1", no: 3, title: "Sync release notes", state: { kind: "active" }, waits: [], op_blockers: [], snooze: null, bot_id: "steve", source: "chat", created: NOW - 90_000, updated: NOW - 90_000, goals: 1, archived: false, project_id: null, priority: "medium", due: null, starred: false, tags: [], accept_mode: "manual", design_gate: false, progress: "整理中", plan_done: 0, plan_total: 1, parent: null, sessions: [], queued: 0 },
  { id: "ST-2", ws: "ws_1", no: 2, title: "Waiting task", state: { kind: "active" }, waits: ["decision"], op_blockers: [], snooze: null, bot_id: "steve", source: "chat", created: NOW - 120_000, updated: NOW - 120_000, goals: 1, archived: false, project_id: null, priority: "medium", due: null, starred: false, tags: [], accept_mode: "manual", design_gate: false, progress: "", plan_done: 0, plan_total: 0, parent: null, sessions: [], queued: 0 },
]
const todos = [
  { id: "td_1", text: "Reply to Morgan", state: "open", item_id: null, matter: null, due: null, due_quote: null, due_kind: null, due_date: "2026-11-16", origin: { kind: "requested", by: "owner" }, writer: "owner", created: 0, updated: 0, closed: null, kind: "todo", parent: null, target_date: null, remind_at: null, snooze_until: null, block_event: null, pri: 0, star: false, recur: null, progress: null, sources: [], people: [] },
  { id: "td_2", text: "Submit report", state: "open", item_id: null, matter: null, due: at(18, 18), due_quote: null, due_kind: null, due_date: null, origin: { kind: "requested", by: "owner" }, writer: "owner", created: 0, updated: 0, closed: null, kind: "todo", parent: null, target_date: null, remind_at: null, snooze_until: null, block_event: null, pri: 1, star: false, recur: null, progress: null, sources: [], people: [] },
]
const calSources = [{ connection_id: "c1", adapter: "ics", status: "active", features: [], ics: { subscribed: true, file: null }, calendars: [{ id: "cal_1", connection_id: "c1", name: "Work", color: null, color_set: false, kind: "primary", role: "owner", share: "private", party_id: "p1", party_name: "Owner", party_set: true, mine: true, scope: "mine", detail: "full", enabled: true, tz: TZ, synced_at: NOW - 60_000, sync_state: "ok", sync_error: null, gone: false }] }]
const calEvents = [{ id: "ev_1", meeting_id: null, calendar: { id: "cal_1", name: "Work", color: null, scope: "mine" }, title: "Sync", all_day: false, start_ms: at(18, 10, 30), end_ms: at(18, 11, 0), start: local(at(18, 10, 30)), end: local(at(18, 11, 0)), status: "confirmed", busy_only: false, version: 1 }]

const emptySummary = {
  range: { from: "2026-11-12", to: "2026-11-18", tz: TZ },
  usage: { coverage: { state: "complete", expected: 0, reported: 0, complete: 0, pending: 0, unavailable: 0, total: 0, input: 0, output: 0, cache_read: 0, cache_write: 0, cost_reported: 0 }, input: 0, output: 0, cache_read: 0, cache_write: 0, reasoning: 0, total: 0, hit_rate: null, est: 0, reported: 0, unpriced_tokens: 0, saved_by_cache: 0, calls: 0, failed_calls: 0, turns: 0, turn_ms: 0, turn_errors: 0, retries: 0, interrupted: 0, tools: 0, tool_errors: 0 },
  spend: { est: 0, reported: 0, unpriced_tokens: 0, unpriced: {}, saved_by_cache: 0, by_source: {}, gateway_by_purpose: {}, priced_by: {}, catalog: { synced: null, tried: null, error: null, models: 0 } },
  throughput: { created: 0, created_by_source: {}, done: 0, dropped: 0, drop_rate: null, wip: 0, delivered: 0, delivered_auto: 0, delivered_manual: 0, net: 0 },
  time: { lead: { p50: null, p85: null, avg: null, sum: 0, n: 0 }, cycle: { p50: null, p85: null, avg: null, sum: 0, n: 0 }, first_deliver: { p50: null, p85: null, avg: null, sum: 0, n: 0 }, wait: { p50: null, p85: null, avg: null, sum: 0, n: 0 }, agent: { p50: null, p85: null, avg: null, sum: 0, n: 0 }, other: { p50: null, p85: null, avg: null, sum: 0, n: 0 }, releases: 0, released: 0, release_success_rate: null, not_released: 0, accept_to_release: { p50: null, p85: null, avg: null, sum: 0, n: 0 } },
  quality: { first_pass: null, first_pass_n: 0, reworks: 0, reworks_per_done: null, unit_retries: 0, fails: {}, fails_per_done: null, stalled_then_done: null, rollbacks: 0, release_unknown: 0, turn_error_rate: null, reopened: 0 },
  human: { decisions: 0, by_kind: {}, response: { p50: null, p85: null, avg: null, sum: 0, n: 0 }, response_by_kind: {}, expired: 0, approval: { sessions: 0, turns: 0, permissions: 0, permissions_by_resolver: {}, questions: 0 }, messages: 0, per_done: null },
  agents: { turns: 0, turn_ms: { p50: null, p85: null, avg: null, sum: 0, n: 0 }, tools: 0, tool_error_rate: null, tool_kinds: {}, retries: 0, retry_success: null, gateway_fallbacks: 0, gateway_failed: 0, permissions: 0, interrupted: 0, cancelled: 0, tokens_per_turn: null, tools_per_turn: null },
  per_item: { tokens: { p50: null, p85: null, avg: null, sum: 0, n: 0 }, est_p50: null, est_avg: null, est_top: [] },
  workflow: null, context_over_80: 0, since: { tokens: null, gateway: null }, prev: null,
}

const errors = []
async function open({ lang = "zh-CN", width = 1440, height = 900, hash = "/#/inbox", owner = true, update = null, macNoHubCap = false, manyHubs = false, withItems = true } = {}) {
  const navCounts = new Map()
  const navRanges = []
  const space = owner ? ws : wsMember
  const shell = {
    version: "0.4.12",
    web_version: "0.4.12",
    owner,
    update,
    workspace: space,
    workspaces: [space, { id: "ws_2", name: "Personal", description: "", item_prefix: "PS", sort: 1, created: 0, role: owner ? "owner" : "member" }],
    bots: [steveBot],
    allBots: [{ id: "steve", name: "Steve", workspaces: ["ws_1", "ws_2"] }],
    projects: [],
    tags: [],
    tagUses: {},
    settings: { theme: "light", onboard: "done" },
    devices: [],
    runtimes: [],
    notifications: [],
    notifySeen: 0,
  }
  const context = await browser.newContext({ viewport: { width, height }, colorScheme: "light", reducedMotion: "reduce", locale: lang, timezoneId: TZ })
  const page = await context.newPage()
  page.setDefaultTimeout(12000)
  await page.clock.setFixedTime(NOW)
  page.on("pageerror", (e) => errors.push(e.message))
  await page.addInitScript(({ lang, macNoHubCap, manyHubs }) => {
    localStorage.setItem("steve-lang", lang)
    localStorage.setItem("steve-onboarded", "1")
    localStorage.setItem("steve-theme", "light")
    if (manyHubs) {
      localStorage.setItem("steve.hubs", JSON.stringify([
        { url: location.origin, name: "Office Mac mini", version: "0.4.12", lastUsed: 200 },
        { url: "https://home.example.test", name: "Home Studio", version: "0.4.12", lastUsed: 100 },
      ]))
    }
    if (macNoHubCap) {
      // macOS bridge WITHOUT shell.chrome.hub: verifies isMacNativeApp is used instead of nativeHubChrome
      window.__STEVE_NATIVE__ = {
        v: 2,
        platform: "macos",
        can: ["hubs.list"],
        call: async (op) => op === "hubs.list"
          ? { hubs: [{ id: "hub_1", name: "Office Mac mini", address: location.origin, current: true, signedIn: true, removable: false }, { id: "hub_2", name: "Home Studio", address: "https://home.example.test", current: false, signedIn: true, removable: true }] }
          : {},
      }
    }
  }, { lang, macNoHubCap, manyHubs })
  await page.route((u) => u.pathname === "/auth/hello" || u.pathname.startsWith("/api/"), async (route) => {
    const req = route.request(), url = new URL(req.url()), path = url.pathname
    const json = (v, status = 200) => route.fulfill({ status, contentType: "application/json", body: JSON.stringify(v) }).catch(() => {})
    if (path === "/auth/hello") return json({ name: "steve", api: 2, version: "0.4.12", login: { token: true, oidc: false } })
    if (path === "/api/shell") return json(shell)
    if (path === "/api/snapshot") return json({ epoch: "ep1", rev: 1, cursor: "1", views: { decision: decisions, item: withItems ? chatItems : [], session: [], message: { views: [], next: null, rev: 1 } } })
    if (path === "/api/stream" || path === "/api/events") return route.fulfill({ status: 200, contentType: "text/event-stream", body: ": ok\n\n" }).catch(() => {})
    if (path === "/api/me") return json({ user: { id: owner ? "owner" : "member", name: owner ? "Alex Lin" : "Sam Wu", email: "user@example.test", role: owner ? "owner" : "member" }, version: "0.4.12", web_version: "0.4.12" })
    if (path === "/api/people/me/avatar") return route.fulfill({ status: 404, body: "" }).catch(() => {})
    if (path === "/api/plugins/themes") return json({ themes: [] })
    if (path === "/api/plugins") return json({ owner, stores: [], installed: [], entries: [] })
    if (path === "/api/onboard") return json({ state: "done" })
    if (path === "/api/hub/info") return json({ version: "0.4.12", web_version: "0.4.12", update })
    if (path === "/api/digest/todos") return json({ todos })
    if (path === "/api/proposals") return json({ attention: [], attention_total: 0, resting: [], observing: [], started_or_closed: [], projects: [], unassigned_count: 0, stale_cleanup_hint: null, weekly_auto_used: 0, settings: { workspace_id: ws.id, weekly_cap_mode: "limit", weekly_cap_limit: 35, weekly_digest_enabled: true, auto_archive_days: 90, repetition_wake_threshold: 3, last_digest_sent_at: null, revision: 1, updated_by: "owner", updated_at: 0 } })
    if (path === "/api/calendar/sources") return json(calSources)
    if (path === "/api/calendar/events") return json({ range: { from: "2026-11-18 00:00", to: "2026-11-18 24:00", tz: TZ, from_ms: 0, to_ms: 0 }, events: calEvents, calendars: [] })
    if (path === "/api/permission-policy") return json({ policy: { mode: "ask", preauthorized: { public_repo_push: true, plugin_repo_merge: true, plugin_install: true }, revision: 1, actor: null }, editable: owner, harnesses: [], unconfined_harnesses: ["Codex"] })
    if (path === "/api/github/repos") return json([])
    if (path === "/api/github/overview") return json({ connections: [], apps: [], repos: [], suggestions: [] })
    if (path === "/api/connections/integrations") {
      const conMulti = {
        id: "con_multi",
        account_id: "acc_multi",
        adapter: "feishu_user",
        adapter_name: "飞书",
        identity: "self",
        name: "Alex Lin",
        handle: "alex",
        provider: "feishu",
        provider_name: "飞书",
        status: "ok",
        health: { last_ok: Date.now() - 60_000, last_error: "", error_at: 0 },
        last_sync: Date.now() - 60_000,
        capabilities: [
          { area: "send_as_you", state: "on", missing_scopes: [], suggested_scopes: [], caps: ["msg.receive"] },
          { area: "calendar", state: "on", missing_scopes: [], suggested_scopes: [], caps: ["cal.read"] },
        ],
        caps: ["msg.receive", "cal.read"],
        available_caps: ["msg.receive", "cal.read"],
        owner: { party_id: "p_alex", name: "Alex Lin", is_me: true },
        linked: [],
        installed: true,
      }
      return json({
        areas: [],
        domains: [],
        providers: [{ id: "feishu", name: "飞书", status: "supported", adapters: [], areas: [{ area: "channel", state: "supported" }, { area: "calendar", state: "supported" }], connections: [conMulti] }],
        callback_urls: [],
        installations: [],
      })
    }
    if (path === "/api/connections/con_multi") {
      return json({ id: "con_multi", account_id: "acc_multi", adapter: "feishu_user", status: "ok", auth: "oauth", caps: ["msg.receive", "cal.read"] })
    }
    if (path === "/api/accounts") return json([])
    if (path === "/api/accounts/rules") return json([])
    if (path === "/api/accounts/systems") return json([])
    if (path === "/api/accounts/adapters") return json([])
    if (path === "/api/vault/status") return json({ initialized: false, keychain: "ok", kek_version: 1, rotating: false })
    if (path === "/api/caps/mcp" || path === "/api/mcp/servers") return json({ servers: [], builtin: [] })
    if (path === "/api/caps/skills" || path === "/api/skills") return json({ skills: [] })
    if (path === "/api/caps/a2a") return json({ agents: [], card_url: "https://hub.example.test/.well-known/agent-card.json" })
    if (path === "/api/flows") return json([])
    if (path === "/api/schedules") return json([])
    if (path === "/api/sources") return json([])
    if (path === "/api/signals") return json({ items: [], counts: { total: 0, need: 0, blocked: 0, failed: 0 }, window: "today" })
    if (path === "/api/flow-settings/allow-private") return json({ hosts: [] })
    if (path === "/api/nodes") return json({ nodes: [] })
    if (path === "/api/access") return json({ clients: [], tokens: [], oidc: null, token_login: true })
    if (path === "/api/hub-metadata") return json({ metadata: { hub_id: "hub_1", display_name: "Office Mac mini", purpose_note: "", revision: 1 } })
    if (path === "/api/health/watch" || path === "/api/health") return json({ status: "ok", warnings: [], alerts: [], reclaims: [], nodes: [] })
    if (path === "/api/updates") return json({ repository: "example/steve", current: { hub: "0.4.12", web: "0.4.12" }, capability: { managed: false, can_execute: false, reason: "", owner }, check: null, operation: null })
    if (path === "/api/settings/models") return json({ steve: { bot_id: "steve", name: "Steve", harness: "codex", model: "gpt-6", bot_effort: null, runs_on: "codex", models: ["gpt-6"], effort: null, note: null, model_note: null }, harnesses: [], max: 3, purposes: [], agents: [] })
    if (path === "/api/summary") return json({ ws: space.id, workspace_name: space.name, thinking: false, hold: null })
    if (path === "/api/notifications") return json([])
    if (path === "/api/conversations/channels") return json({ channels: [] })
    if (path === "/api/conversations") return json({ conversations: [], has_more: false, next_offset: null, total: 0 })
    if (path === "/api/system/web-perf" && req.method() === "POST") {
      const body = req.postDataJSON()
      for (const [k, n] of Object.entries(body?.nav_opens ?? {})) navCounts.set(k, (navCounts.get(k) ?? 0) + Number(n))
      return json({ ok: true })
    }
    if (path === "/api/stats/summary") return json(emptySummary)
    if (path === "/api/stats/nav") {
      const range = url.searchParams.get("range") || "7d"
      navRanges.push(range)
      const merged = new Map(navCounts)
      if (range === "30d" || range === "all") merged.set("chat", (merged.get("chat") ?? 0) + 10)
      if (range === "all") merged.set("chat", (merged.get("chat") ?? 0) + 20)
      const items = [...merged.entries()].map(([item, opens]) => ({ item, opens })).sort((a, b) => b.opens - a.opens || a.item.localeCompare(b.item))
      const from = range === "all" ? "2026-10-01" : range === "30d" ? "2026-10-20" : "2026-11-12"
      return json({ range, from, to: "2026-11-18", total: items.reduce((s, x) => s + x.opens, 0), items })
    }
    if (path === "/api/system/backup" || path === "/api/system/disk" || path === "/api/system/outbox" || path.startsWith("/api/devices") || path.startsWith("/api/nodes") || path.startsWith("/api/github")) return json({ error: "fixture" }, 503)
    return json({ error: "fixture" }, 404)
  })
  await page.goto(base + hash)
  return { page, navCounts, navRanges, close: () => context.close() }
}

const EXPECTED = {
  "zh-CN": {
    groups: [
      { id: "today", label: null, items: [["chat", "对话"], ["inbox", "待我决定"], ["items", "事项"], ["calendar", "日历"], ["todos", "我的待办"]] },
      { id: "work", label: "工作", items: [["proposals", "提议池"], ["projects", "项目"], ["knowledge", "知识"]] },
      { id: "messages", label: "消息与人", items: [["feed", "信息流"], ["channels", "群聊与私聊"], ["mail", "邮件"], ["contacts", "联系人"]] },
      { id: "automate", label: "Bot 与自动化", items: [["bots", "Bot"], ["sessions", "会话"], ["auto", "自动化"], ["stats", "统计"]] },
    ],
    settingsLabel: "设置",
    titles: { inbox: "待我决定", todos: "我的待办", items: "事项" },
    ranges: { d30: "近 30 天", all: "全部" },
    tabs: [["chat", "对话"], ["inbox", "待我决定"], ["items", "事项"], ["calendar", "日历"], ["todos", "我的待办"]],
  },
  en: {
    groups: [
      { id: "today", label: null, items: [["chat", "Chat"], ["inbox", "Decisions"], ["items", "Items"], ["calendar", "Calendar"], ["todos", "My todos"]] },
      { id: "work", label: "Work", items: [["proposals", "Proposals"], ["projects", "Projects"], ["knowledge", "Knowledge"]] },
      { id: "messages", label: "Messages & people", items: [["feed", "Feed"], ["channels", "Chats"], ["mail", "Mail"], ["contacts", "Contacts"]] },
      { id: "automate", label: "Bots & automation", items: [["bots", "Bots"], ["sessions", "Sessions"], ["auto", "Automation"], ["stats", "Stats"]] },
    ],
    settingsLabel: "Settings",
    titles: { inbox: "Decisions", todos: "My todos", items: "Items" },
    ranges: { d30: "30 days", all: "All time" },
    tabs: [["chat", "Chat"], ["inbox", "Decisions"], ["items", "Items"], ["calendar", "Calendar"], ["todos", "My todos"]],
  },
}

try {
  // 1. Both locales: 4 groups (15 items), badges (incl. items gray running count), distinct icons, footer Settings, Stats nav usage
  for (const lang of ["zh-CN", "en"]) {
    const exp = EXPECTED[lang]
    const f = await open({ lang, manyHubs: true, update: { version: "0.4.13", owner: true } })
    try {
      const { page, navCounts, navRanges } = f
      await page.locator("[data-sidebar-nav]").waitFor()
      await page.locator('[data-nav-count="todos"]').waitFor()
      await page.locator('[data-nav-count="items"]').waitFor()
      await page.locator("[data-nav-next]").waitFor()

      const groups = await page.locator("[data-sidebar-nav] [data-nav-group]").evaluateAll((gs) => gs.map((g) => ({
        id: g.getAttribute("data-nav-group"),
        label: g.querySelector('[data-sidebar="group-label"]')?.textContent?.trim() ?? null,
        items: [...g.querySelectorAll("[data-nav]")].map((a) => [a.getAttribute("data-nav"), a.textContent.trim()]),
      })))
      assert.deepEqual(groups, exp.groups, `${lang} desktop sidebar 4 groups / 16 items`)
      assert.equal(groups.reduce((n, g) => n + g.items.length, 0), 16)

      // 事项 uses SquareKanbanIcon, visually distinct from 我的待办's ListChecksIcon
      const itemsSvg = await page.locator('[data-nav="items"] svg').evaluate((s) => s.innerHTML)
      const todosSvg = await page.locator('[data-nav="todos"] svg').evaluate((s) => s.innerHTML)
      assert.notEqual(itemsSvg, todosSvg, `${lang}: items and todos icons differ`)

      // Standalone Settings row in footer with ⌘, hint and owner-only blue dot
      const settingsLink = page.locator('[data-sidebar-footer-nav] [data-nav="settings"]')
      await settingsLink.waitFor()
      assert.ok((await settingsLink.innerText()).includes(exp.settingsLabel))
      assert.equal((await settingsLink.locator("[data-settings-kbd]").innerText()).trim(), "⌘,")
      assert.equal(await settingsLink.locator("[data-sidebar-settings-dot]").count(), 1)

      // No standalone Hub switcher or running pill in sidebar
      assert.equal(await page.locator("[data-hub-switch]").count(), 0)
      assert.equal(await page.locator("[data-sidebar-running]").count(), 0)

      // Combined Place menu shows 2nd-line Hub name when >1 Hub, and lists both Workspace & Hub groups
      assert.equal((await page.locator("[data-place-hub]").innerText()).trim(), "Office Mac mini")
      await page.locator("[data-place-switch]").click()
      await page.locator("[data-place-menu]").waitFor()
      assert.equal(await page.locator("[data-place-ws-group]").count(), 1)
      assert.equal(await page.locator("[data-place-hub-group]").count(), 1)
      assert.equal(await page.locator("[data-hub-devices]").count(), 0, "设备与连接 removed from Hub menu")
      await page.keyboard.press("Escape")
      await page.locator("[data-place-menu]").waitFor({ state: "detached" })

      // Badges: inbox orange (2 decide: ST-1 & ST-2), items gray (1 running: ST-3, excluding waiting ST-1 & ST-2), todos gray (2), calendar time (10:30)
      assert.equal((await page.locator("[data-inbox-badge]").innerText()).trim(), "2")
      assert.equal((await page.locator('[data-nav-count="items"]').innerText()).trim(), "1")
      assert.match((await page.locator('[data-nav-count="items"]').getAttribute("title")) ?? "", lang === "zh-CN" ? /1 件在做.*2 件/ : /1 in progress.*2 waiting/)
      assert.equal((await page.locator('[data-nav-count="todos"]').innerText()).trim(), "2")
      assert.equal((await page.locator("[data-nav-next]").innerText()).trim(), "10:30")

      // Disambiguated page titles + RunningNowPill mounted on Items desktop toolbar
      assert.equal((await page.locator("h1").innerText()).trim(), exp.titles.inbox)
      await page.locator('[data-nav="items"]').click()
      await page.waitForFunction((want) => document.querySelector("h1")?.textContent?.trim() === want, exp.titles.items)
      await page.locator("[data-items-activity] .ui-rnc__trigger").waitFor()
      await page.locator('[data-nav="todos"]').click()
      await page.waitForFunction((want) => document.querySelector("h1")?.textContent?.trim() === want, exp.titles.todos)

      // ⌘K command palette keeps consistent labels
      await page.keyboard.press("ControlOrMeta+k")
      const palette = page.locator("[data-command-palette]")
      await palette.waitFor()
      assert.equal((await palette.locator('[data-cmd-page="inbox"]').innerText()).trim(), exp.titles.inbox)
      assert.equal((await palette.locator('[data-cmd-page="todos"]').innerText()).trim(), exp.titles.todos)
      assert.equal((await palette.locator('[data-cmd-page="items"]').innerText()).trim(), exp.titles.items)
      await page.keyboard.press("Escape")
      await palette.waitFor({ state: "detached" })

      // Stats lives inside automate group and records navigation opens
      await page.locator('[data-nav-group="automate"] [data-nav="stats"]').click()
      const navStats = page.locator("[data-nav-usage]")
      await navStats.locator('[data-nav-usage-row="inbox"]').waitFor()
      assert.equal(navCounts.get("inbox"), 1)
      assert.equal(navCounts.get("items"), 1)
      assert.equal(navCounts.get("todos"), 1)
      assert.equal(navCounts.get("stats"), 1)
      await page.locator('[data-nav-usage-controls] [data-seg="30d"]').click()
      await page.locator('[data-nav-usage="30d"] [data-nav-usage-row="chat"]').waitFor()
      await page.locator('[data-nav-usage-controls] [data-seg="all"]').click()
      await page.locator('[data-nav-usage="all"] [data-nav-usage-row="chat"]').waitFor()
      assert.deepEqual(navRanges.slice(-3), ["7d", "30d", "all"])

      // ⌘, opens Settings in browser mode and swaps left sidebar to SettingsSidebar
      await page.keyboard.press("ControlOrMeta+,")
      await page.waitForFunction(() => location.hash === "#/settings")
      await page.locator('[data-settings-sidebar] [data-settings-cat="general"][aria-current="page"]').waitFor()
    } finally { await f.close() }
  }

  // 2. Collapsed icon rail: 3 hairline group separators, numeric badges visible, calendar hidden, state remembered across reload
  {
    const f = await open({ lang: "zh-CN", hash: "/#/items", update: { version: "0.4.13", owner: true } })
    try {
      const { page } = f
      await page.locator('[data-nav-count="items"]').waitFor()
      await page.locator('[data-nav-count="todos"]').waitFor()
      await page.locator("[data-nav-next]").waitFor()
      await page.locator("[data-sidebar-toggle]").click()
      await page.waitForFunction(() => document.querySelector("[data-slot=sidebar]")?.getAttribute("data-state") === "collapsed")

      assert.equal(await page.locator("[data-rail-sep]:visible").count(), 3, "3 hairline separators between 4 rail groups")
      assert.equal(await page.locator("[data-inbox-badge]").isVisible(), true, "inbox orange badge stays visible on rail")
      assert.equal(await page.locator('[data-nav-count="items"]').isVisible(), true, "items gray badge stays visible on rail")
      assert.equal(await page.locator('[data-nav-count="todos"]').isVisible(), true, "todos gray badge stays visible on rail")
      assert.equal(await page.locator("[data-nav-next]").isVisible(), false, "calendar HH:MM stays hidden on rail")
      assert.equal(await page.locator("[data-rail-settings-dot]").isVisible(), true, "owner update dot visible on rail Settings icon")

      // Reload remembers collapsed state via sidebar_state cookie
      await page.reload()
      await page.locator("[data-slot=sidebar]").waitFor()
      assert.equal(await page.locator("[data-slot=sidebar]").getAttribute("data-state"), "collapsed", "collapsed rail survives reload")

      // Expand back and verify expanded also survives reload
      await page.keyboard.press("ControlOrMeta+b")
      await page.waitForFunction(() => document.querySelector("[data-slot=sidebar]")?.getAttribute("data-state") === "expanded")
      await page.reload()
      await page.locator("[data-slot=sidebar]").waitFor()
      assert.equal(await page.locator("[data-slot=sidebar]").getAttribute("data-state"), "expanded", "expanded sidebar survives reload")
    } finally { await f.close() }
  }

  // 3. Chat starts collapsed to icon rail; ⌘B must NOT toggle inside <input>, <textarea>, or contentEditable
  {
    const f = await open({ lang: "zh-CN", hash: "/#/" })
    try {
      const { page } = f
      await page.locator('[data-composer="chat"]').waitFor()
      const state = () => page.locator("[data-slot=sidebar]").getAttribute("data-state")
      assert.equal(await state(), "collapsed", "Chat route defaults to collapsed icon rail")

      // Composer textarea
      const ta = page.locator("textarea").first()
      await ta.focus()
      await page.keyboard.press("ControlOrMeta+b")
      await page.waitForTimeout(100)
      assert.equal(await state(), "collapsed", "⌘B ignored inside textarea")

      // Synthetic <input>, <select>, and contentEditable element
      await page.evaluate(() => {
        const i = document.createElement("input")
        i.id = "test-cmdb-input"
        document.body.appendChild(i)
        const s = document.createElement("select")
        s.id = "test-cmdb-select"
        const o = document.createElement("option")
        o.value = "a"
        o.textContent = "A"
        s.appendChild(o)
        document.body.appendChild(s)
        const ce = document.createElement("div")
        ce.id = "test-cmdb-ce"
        ce.contentEditable = "true"
        ce.textContent = "hello"
        document.body.appendChild(ce)
      })
      // MF1: ⌘, / Ctrl+, must NOT close dialogs or navigate away while inside editable targets
      for (const sel of ["textarea", "#test-cmdb-input", "#test-cmdb-select", "#test-cmdb-ce"]) {
        await page.locator(sel).first().focus()
        await page.keyboard.press("Control+,")
        await page.waitForTimeout(80)
        assert.equal(await page.evaluate(() => location.hash || "#/"), "#/", `Ctrl+, ignored inside ${sel}`)
        await page.keyboard.press("Meta+,")
        await page.waitForTimeout(80)
        assert.equal(await page.evaluate(() => location.hash || "#/"), "#/", `Meta+, ignored inside ${sel}`)
      }
      // Inside an open dialog input (NewItem / command sheet), ⌘, must NOT close the dialog or leave
      await page.keyboard.press("ControlOrMeta+k")
      const cmdPalette = page.locator("[data-command-palette]")
      await cmdPalette.waitFor()
      const cmdInput = cmdPalette.locator("input").first()
      await cmdInput.focus()
      await page.keyboard.press("Control+,")
      await page.waitForTimeout(80)
      assert.equal(await cmdPalette.count(), 1, "Ctrl+, inside command palette input keeps dialog open")
      assert.equal(await page.evaluate(() => location.hash || "#/"), "#/", "Ctrl+, inside dialog input does not navigate")
      await page.keyboard.press("Escape")
      await cmdPalette.waitFor({ state: "detached" })

      await page.locator("#test-cmdb-input").focus()
      await page.keyboard.press("ControlOrMeta+b")
      await page.waitForTimeout(100)
      assert.equal(await state(), "collapsed", "⌘B ignored inside input")

      await page.locator("#test-cmdb-ce").focus()
      await page.keyboard.press("ControlOrMeta+b")
      await page.waitForTimeout(100)
      assert.equal(await state(), "collapsed", "⌘B ignored inside contentEditable")

      // Outside editable controls, ⌘B expands Chat cleanly in memory without persisting cookies, and reload returns to icon rail
      await page.evaluate(() => { (document.activeElement)?.blur?.() })
      await page.keyboard.press("ControlOrMeta+b")
      await page.waitForFunction(() => document.querySelector("[data-slot=sidebar]")?.getAttribute("data-state") === "expanded")
      assert.doesNotMatch(await page.evaluate(() => document.cookie), /sidebar_state_chat/)
      assert.doesNotMatch(await page.evaluate(() => document.cookie), /(?:^|;\s*)sidebar_state=/)
      await page.reload()
      await page.locator('[data-composer="chat"]').waitFor()
      assert.equal(await state(), "collapsed", "reloading Chat resets temporary sidebar expansion to icon rail")
      await page.keyboard.press("ControlOrMeta+,")
      await page.waitForFunction(() => location.hash.startsWith("#/settings"), null, { timeout: 5000 })
      await page.evaluate(() => { location.hash = "#/" })
      await page.waitForFunction(() => location.hash === "#/")
      await page.evaluate(() => { (document.activeElement)?.blur?.() })
      await page.keyboard.press("g")
      await page.keyboard.press("s")
      await page.waitForFunction(() => location.hash.startsWith("#/settings"), null, { timeout: 5000 })
    } finally { await f.close() }
  }

  // 4. 对话 (chat) stays highlighted on #/, #/c/..., #/im, and #/im/...
  {
    const f = await open({ lang: "zh-CN", hash: "/#/" })
    try {
      const { page } = f
      await page.locator('[data-nav="chat"]').waitFor()
      for (const route of ["#/", "#/c/chan%3Aroom1", "#/im", "#/im/con_1"]) {
        await page.evaluate((h) => { location.hash = h }, route)
        await page.waitForFunction(() => document.querySelector('[data-nav="chat"]')?.getAttribute("aria-current") === "page", null, { timeout: 5000 })
      }
    } finally { await f.close() }
  }

  // 5. Mac native app WITHOUT shell.chrome.hub: Hub section & 2nd line hidden; ⌘, hidden everywhere & ignored
  {
    const f = await open({ lang: "zh-CN", hash: "/#/inbox", macNoHubCap: true, manyHubs: true })
    try {
      const { page } = f
      await page.locator("[data-place-switch]").waitFor()
      assert.equal(await page.locator("[data-place-hub]").count(), 0, "Mac app hides 2nd-line Hub subtitle")
      await page.locator("[data-place-switch]").click()
      await page.locator("[data-place-menu]").waitFor()
      assert.equal(await page.locator("[data-place-hub-group]").count(), 0, "Mac app hides Hub group without shell.chrome.hub")
      await page.keyboard.press("Escape")

      assert.equal(await page.locator("[data-settings-kbd]").count(), 0, "Mac app hides footer ⌘, hint")
      await page.locator("[data-account]").click()
      await page.locator("[data-account-menu]").waitFor()
      assert.equal(await page.locator("[data-account-settings-kbd]").count(), 0, "Mac app hides Account menu ⌘, hint")
      await page.locator("[data-account-shortcuts]").click()
      await page.locator("[data-shortcuts-dialog]").waitFor()
      assert.equal(await page.locator('[data-shortcut-row="⌘,"]').count(), 0, "Mac app hides ⌘, row in Shortcuts dialog")
      await page.keyboard.press("Escape")

      await page.keyboard.press("ControlOrMeta+,")
      await page.waitForTimeout(100)
      assert.equal(await page.evaluate(() => location.hash), "#/inbox", "Mac app does not hijack ⌘, in web")
    } finally { await f.close() }
  }

  // 6. Account menu: inline 3-way theme switch, role line, Shortcuts dialog, non-owner hides update dot/row
  {
    const f = await open({ lang: "zh-CN", hash: "/#/inbox", owner: true, update: { version: "0.4.13", owner: true } })
    try {
      const { page } = f
      await page.locator("[data-account]").click()
      const menu = page.locator("[data-account-menu]")
      await menu.waitFor()
      assert.equal((await menu.locator("[data-account-roles]").innerText()).trim(), "Hub 管理员 · Sample space的主人")
      await menu.locator('[data-account-theme] [aria-label="深色"]').click()
      await page.waitForFunction(() => document.documentElement.classList.contains("dark"))
      await menu.locator('[data-account-theme] [aria-label="浅色"]').click()
      await page.waitForFunction(() => !document.documentElement.classList.contains("dark"))
      await menu.locator("[data-account-shortcuts]").click()
      await page.locator("[data-shortcuts-dialog]").waitFor()
      assert.equal(await page.locator('[data-shortcut-row="⌘,"]').count(), 1)
      await page.keyboard.press("Escape")
    } finally { await f.close() }

    // Non-owner member: no blue dot, no upgrade notice even when update payload exists with owner=false
    const m = await open({ lang: "zh-CN", hash: "/#/inbox", owner: false, update: { version: "0.4.13", owner: false } })
    try {
      const { page } = m
      await page.locator("[data-account]").waitFor()
      assert.equal(await page.locator("[data-sidebar-settings-dot]").count(), 0)
      await page.locator("[data-account]").click()
      await page.locator("[data-account-menu]").waitFor()
      assert.equal((await page.locator("[data-account-roles]").innerText()).trim(), "Sample space的成员")
      assert.equal(await page.locator("[data-sidebar-hub-update]").count(), 0)
    } finally { await m.close() }
  }

  // 7. Automation 4th tab (信号); canonical routes render non-blank pages; a former top-level route or an unknown
  //    Settings category lands on the normal fallback (admin & non-admin)
  {
    const f = await open({ lang: "zh-CN", hash: "/#/auto/rules", owner: true })
    try {
      const { page } = f
      await page.locator('[data-seg="signals"]').waitFor()
      await page.locator('[data-seg="signals"]').click()
      await page.waitForFunction(() => location.hash === "#/auto/signals")

      const nonBlank = async (hash) => {
        await page.waitForFunction(() => (document.querySelector('[data-slot="sidebar-inset"]')?.textContent?.trim().length ?? 0) > 0, null, { timeout: 5000 })
          .catch(async () => {
            const html = await page.evaluate(() => document.querySelector('[data-slot="sidebar-inset"]')?.innerHTML?.slice(0, 300) ?? "<missing>")
            assert.fail(`blank page on ${hash}; html=${html}; errors=${JSON.stringify(errors)}`)
          })
      }
      const canonical = [
        "#/auto/signals?g=blocked",
        "#/settings/connections",
        "#/settings/caps/skills",
        "#/settings/vault",
        "#/settings/mydevices",
        "#/settings/devices",
        "#/settings/health",
        "#/settings/connections/github",
        "#/settings/retention",
        "#/settings/models",
      ]
      for (const hash of canonical) {
        await page.evaluate((h) => { location.hash = h }, hash)
        await nonBlank(hash)
        assert.equal(await page.evaluate(() => location.hash), hash, `${hash} is not rewritten`)
      }
      // a former top-level route is an unknown route: the chat fallback, never a blank page
      await page.evaluate(() => { location.hash = "#/devices/hub" })
      await nonBlank("#/devices/hub")
      assert.equal(await page.evaluate(() => location.hash), "#/devices/hub")
      // an unknown Settings category gets the explicit Settings fallback
      await page.evaluate(() => { location.hash = "#/settings/data" })
      await page.locator('[data-settings-fallback="unknown"]').waitFor()

      // MF2: ?focus=calendar reaches ConnectionDetailView
      await page.evaluate(() => { location.hash = "#/settings/connections/connections/con_multi?focus=calendar" })
      const calSec = page.locator('section[data-detail-section="calendar"]')
      await calSec.waitFor()
      assert.match((await calSec.getAttribute("class")) ?? "", /\bscroll-mt-6\b/, "MF2: calendar section receives focus class scroll-mt-6")

      // OAuth error callback (`/#/settings/connections/accounts?error=…`): the toast shows and the query is cleaned
      await page.evaluate(() => { location.hash = "#/settings/connections/accounts?error=oauth+denied" })
      await page.waitForFunction(() => location.hash === "#/settings/connections/accounts", null, { timeout: 5000 })
      await page.getByText("oauth denied").first().waitFor()
    } finally { await f.close() }

    // Non-admin: #/settings/health & #/settings/devices render A2's explicit forbidden notice (never blank).
    const m = await open({ lang: "zh-CN", hash: "/#/settings/health", owner: false })
    try {
      await m.page.locator('[data-settings-fallback="forbidden"]').waitFor()
      await m.page.evaluate(() => { location.hash = "#/settings/devices" })
      await m.page.locator('[data-settings-fallback="forbidden"]').waitFor()
    } finally { await m.close() }
  }

  // 8. Mobile 390px: bottom tabs unchanged, RunningNowPill only on Items header (not on 我的), 我的 regrouped, zero overflow
  {
    const f = await open({ lang: "zh-CN", width: 390, height: 844, hash: "/#/items", update: { version: "0.4.13", owner: true } })
    try {
      const { page } = f
      await page.locator("[data-mobile-tabs]").waitFor()
      const tabs = await page.locator("[data-mobile-tabs] a").evaluateAll((as) => as.map((a) => [a.getAttribute("data-tab"), a.querySelector("span")?.textContent?.trim()]))
      assert.deepEqual(tabs, EXPECTED["zh-CN"].tabs, "mobile tab bar order and labels")
      await page.locator("[data-items-activity-mobile] .ui-rnc__trigger").waitFor()
      assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), "mobile Items fits without horizontal overflow")

      await page.locator("[data-mine]").click()
      await page.locator("[data-more-me]").waitFor()
      await page.waitForFunction(() => document.querySelector("[data-more-me]")?.textContent?.includes("Alex Lin"))
      assert.equal(await page.locator(".steve-rn-head:visible").count(), 0, "no running pill on mobile 我的")
      assert.equal(await page.locator("[data-more-place]").count(), 1, "combined Workspace/Hub row on mobile 我的")
      const moreGroups = await page.locator("[data-more-group]").evaluateAll((gs) => gs.map((g) => ({
        id: g.getAttribute("data-more-group"),
        items: [...g.querySelectorAll("[data-more-nav]")].map((r) => r.getAttribute("data-more-nav")),
      })))
      assert.deepEqual(moreGroups, [
        { id: "work", items: ["projects", "knowledge"] },
        { id: "messages", items: ["feed", "channels", "mail", "contacts"] },
        { id: "automate", items: ["bots", "sessions", "auto", "stats"] },
      ])
      const settingsBlock = await page.locator("[data-more-settings-block] [data-more-nav]").evaluateAll((rs) => rs.map((r) => r.getAttribute("data-more-nav")))
      assert.deepEqual(settingsBlock, ["settings/look", "settings/permissions", "settings"])
      assert.equal(await page.locator("[data-more-settings-dot]").count(), 1)
      assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), "mobile More page fits without horizontal overflow")
    } finally { await f.close() }
  }

  // 9. Main chat first screen: collapsed icon rail by default, waiting count unified on sidebar inbox badge
  {
    const f = await open({ lang: "zh-CN", width: 1440, height: 900, hash: "/#/" })
    try {
      const { page } = f
      await page.locator("[data-sidebar-nav]").waitFor()
      await page.locator('[data-composer="chat"]').waitFor()
      assert.equal(await page.locator("[data-slot=sidebar]").getAttribute("data-state"), "collapsed")
      const decideExpected = decisions.filter((d) => d.tier === "decide").length
      assert.equal((await page.locator("[data-inbox-badge]").innerText()).trim(), String(decideExpected))
      assert.equal(await page.locator("[data-sidebar-running]").count(), 0)
      assert.equal(await page.locator("[data-rail-count]").count(), 0)
      assert.equal(await page.locator("[data-rail-waiting]").count(), 0)
      if ((await page.locator('[data-rail="aside"]').count()) === 0) await page.locator("[data-rail-toggle]").click()
      await page.locator('[data-rail="aside"]').waitFor()
      assert.equal(await page.locator("[data-rail-wait]").count(), 0)
    } finally { await f.close() }
  }

  assert.deepEqual(errors, [])
  console.log(JSON.stringify({
    passed: true,
    scenarios: [
      "zh-CN & en 4 groups / 15 items + items gray badge + distinct icon",
      "collapsed rail hairlines + visible numeric badges + reload persistence",
      "⌘B editable-target guard",
      "Chat highlight on #/, #/c/..., #/im, #/im/...",
      "Mac app hides Hub group & ⌘, without shell.chrome.hub",
      "Account menu roles + inline theme + shortcuts + owner-only update indicator",
      "Automation 4th tab Signals + canonical routes and fallbacks (admin & non-admin + OAuth error toast)",
      "mobile 390 tabs + Items header pill + More regrouping + zero overflow",
      "chat first screen single waiting badge",
    ],
  }))
} finally { await browser.close() }
