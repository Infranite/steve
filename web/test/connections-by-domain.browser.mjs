// Real Connections by-domain overview and single-connection detail page over mocked Hub APIs.
// Verifies split Feishu connections (openlark IM vs openlark-connector Calendar) project cleanly
// into separate capability domains, healthy rows render no status badges, abnormal states surface
// cleanly, and Connection Detail shows only the capabilities the connection actually has.
import assert from "node:assert/strict"
import { mkdirSync } from "node:fs"
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright")

const browser = await chromium.launch({
  headless: true,
  ...(process.env.PLAYWRIGHT_EXECUTABLE ? { executablePath: process.env.PLAYWRIGHT_EXECUTABLE } : {}),
})
const base = process.env.STEVE_TEST_WEB || "http://127.0.0.1:5219"
const shots = process.env.STEVE_TEST_SHOTS
if (shots) mkdirSync(shots, { recursive: true })

const now = Date.now()
const okHealth = { last_ok: now - 60_000, last_error: "", error_at: 0 }

function makeFixture(capsChat, pausedChat) {
  const openlarkChat = {
    id: "con_29eaf",
    account_id: "acc_chat",
    adapter: "ext_ws",
    adapter_name: "External channel",
    provider: "feishu",
    provider_name: "飞书 / Lark",
    plugin_id: "openlark",
    identity: "self",
    name: "张明",
    handle: "lark-1:id:u_100",
    status: pausedChat ? "paused" : "ok",
    installed: true,
    health: okHealth,
    last_sync: now - 60_000,
    caps: [...capsChat],
    available_caps: ["msg.receive", "msg.send_as_user"],
    capabilities: [
      { area: "channel", state: capsChat.includes("msg.receive") ? "on" : "off", missing_scopes: [], suggested_scopes: [], caps: capsChat.includes("msg.receive") ? ["msg.receive"] : [] },
      { area: "send_as_you", state: capsChat.includes("msg.send_as_user") ? "on" : "off", missing_scopes: [], suggested_scopes: [], caps: capsChat.includes("msg.send_as_user") ? ["msg.send_as_user"] : [] },
    ],
    owner: { party_id: "p_me", name: "张明", is_me: true },
    linked: [{ domain: "im", count: 12, href: "#/channels/acc/con_29eaf" }],
  }
  const openlarkCal = {
    id: "con_43a8",
    account_id: "acc_cal",
    adapter: "ext_ws",
    adapter_name: "External channel",
    provider: "feishu",
    provider_name: "飞书 / Lark",
    plugin_id: "openlark-connector",
    identity: "self",
    name: "张明",
    handle: "lark-cal:id:u_100",
    status: "ok",
    installed: true,
    health: okHealth,
    last_sync: now - 180_000,
    caps: ["msg.receive"],
    available_caps: ["msg.receive", "msg.send_as_user"],
    capabilities: [
      { area: "calendar", state: "on", missing_scopes: [], suggested_scopes: [], caps: ["cal.read"] },
    ],
    owner: { party_id: "p_me", name: "张明", is_me: true },
    linked: [{ domain: "calendar", count: 19, active: 6, href: "#/calendar" }],
  }
  const icsConn = {
    id: "con_ics",
    account_id: "acc_ics",
    adapter: "ics",
    adapter_name: "ICS",
    provider: "ics",
    provider_name: "ICS 日历",
    identity: "account",
    name: "节假日订阅",
    handle: "holidays.ics",
    status: "ok",
    installed: true,
    health: okHealth,
    last_sync: now - 600_000,
    caps: ["cal.read"],
    available_caps: ["cal.read"],
    capabilities: [
      { area: "calendar", state: "on", missing_scopes: [], suggested_scopes: [], caps: ["cal.read"] },
    ],
    linked: [{ domain: "calendar", count: 1, active: 1, href: "#/calendar" }],
  }
  const ghConn = {
    id: "con_gh",
    account_id: "acc_gh",
    adapter: "github_app",
    adapter_name: "GitHub App",
    provider: "github",
    provider_name: "GitHub",
    identity: "app",
    name: "acme-bot[bot]",
    handle: "acme-bot[bot]",
    status: "ok",
    installed: true,
    health: okHealth,
    last_sync: now - 300_000,
    caps: ["repo.read", "repo.write"],
    available_caps: ["repo.read", "repo.write"],
    capabilities: [
      { area: "repo", state: "on", missing_scopes: [], suggested_scopes: [], caps: ["repo.read", "repo.write"] },
    ],
    linked: [{ domain: "repo", count: 4, active: 4, href: "#/github" }],
  }
  const botWarn = {
    id: "con_bot",
    account_id: "acc_bot",
    adapter: "feishu_app",
    adapter_name: "机器人",
    provider: "feishu",
    provider_name: "飞书 / Lark",
    identity: "bot",
    name: "值班助手",
    handle: "cli_demo",
    status: "ok",
    installed: true,
    health: okHealth,
    last_sync: now - 120_000,
    caps: ["msg.receive", "msg.send"],
    available_caps: ["msg.receive", "msg.send"],
    capabilities: [
      { area: "channel", state: "missing", missing_scopes: ["im:chat:readonly"], suggested_scopes: [], caps: [] },
    ],
    linked: [{ domain: "im", count: 5, href: "#/channels/acc/con_bot" }],
  }
  return {
    areas: [
      { id: "channel", label: "渠道" },
      { id: "calendar", label: "日历" },
      { id: "repo", label: "代码仓库" },
      { id: "mail", label: "邮件" },
    ],
    domains: [
      { id: "im", label: "消息（IM）", areas: ["channel", "send_as_you"] },
      { id: "calendar", label: "日历", areas: ["calendar"] },
      { id: "docs", label: "文档与知识", areas: ["docs", "sheets"] },
      { id: "directory", label: "通讯录与组织架构", areas: ["directory"] },
      { id: "mail", label: "邮件", areas: ["mail"] },
      { id: "repo", label: "代码托管", areas: ["repo"] },
      { id: "tasks", label: "任务、会议与审批", areas: ["tasks", "approval", "minutes"] },
    ],
    callback_urls: [],
    providers: [
      {
        id: "feishu",
        name: "飞书 / Lark",
        status: "supported",
        adapters: [{ id: "feishu_app", name: "机器人", identity: "bot", auth: "credential", device: false, capabilities: [], pairing: null, channel: null }],
        areas: [{ area: "channel", state: "supported" }, { area: "calendar", state: "supported" }],
        connections: [openlarkChat, botWarn, openlarkCal],
      },
      {
        id: "ics",
        name: "ICS 日历",
        status: "supported",
        adapters: [{ id: "ics", name: "ICS", identity: "account", auth: "credential", device: false, capabilities: [], pairing: null, channel: null }],
        areas: [{ area: "calendar", state: "supported" }],
        connections: [icsConn],
      },
      {
        id: "github",
        name: "GitHub",
        status: "supported",
        adapters: [{ id: "github_app", name: "GitHub App", identity: "app", auth: "managed", device: false, capabilities: [], pairing: null, channel: null }],
        areas: [{ area: "repo", state: "supported" }],
        connections: [ghConn],
      },
      {
        id: "mail",
        name: "邮箱",
        status: "supported",
        adapters: [{ id: "imap", name: "IMAP", identity: "account", auth: "credential", device: false, capabilities: [], pairing: null, channel: null }],
        areas: [{ area: "mail", state: "supported" }],
        connections: [],
      },
      {
        id: "ext_ws",
        name: "其他聊天工具",
        status: "supported",
        adapters: [{ id: "ext_ws", name: "其他聊天工具", identity: "self", auth: "credential", device: false, capabilities: [], pairing: null, channel: null }],
        areas: [{ area: "channel", state: "supported" }],
        connections: [],
      },
    ],
    installations: [
      { id: "con_29eaf", provider: "feishu", provider_name: "飞书 / Lark", name: "张明", status: "ok", missing: 0, identities: [{ kind: "you", connection: openlarkChat }] },
      { id: "con_43a8", provider: "feishu", provider_name: "飞书 / Lark", name: "张明", status: "ok", missing: 0, identities: [{ kind: "you", connection: openlarkCal }] },
      { id: "con_bot", provider: "feishu", provider_name: "飞书 / Lark", name: "值班助手", status: "ok", missing: 1, identities: [{ kind: "steve", connection: botWarn }] },
      { id: "con_ics", provider: "ics", provider_name: "ICS 日历", name: "节假日订阅", status: "ok", missing: 0, identities: [{ kind: "you", connection: icsConn }] },
      { id: "con_gh", provider: "github", provider_name: "GitHub", name: "acme-bot[bot]", status: "ok", missing: 0, identities: [{ kind: "steve", connection: ghConn }] },
    ],
  }
}

const calSource = {
  connection_id: "con_43a8",
  adapter: "ext_ws",
  status: "ok",
  features: ["changes"],
  ics: null,
  calendars: [
    { id: "cal_1", connection_id: "con_43a8", name: "张明（主日历）", color: "#2563eb", kind: "primary", role: "owner", share: "private", party_id: "p_me", party_name: "张明", party_set: true, mine: true, detail: "full", enabled: true, tz: "Asia/Shanghai", synced_at: now - 180_000, sync_state: "ok", sync_error: null, gone: false },
    { id: "cal_2", connection_id: "con_43a8", name: "研发周会", color: "#16a34a", kind: "team", role: "writer", share: "details", party_id: "p_me", party_name: "张明", party_set: true, mine: true, detail: "full", enabled: true, tz: "Asia/Shanghai", synced_at: now - 180_000, sync_state: "ok", sync_error: null, gone: false },
    { id: "cal_3", connection_id: "con_43a8", name: "王敏 · 日程", color: "#9333ea", kind: "shared", role: "free_busy", share: "busy", party_id: "p_wm", party_name: "王敏", party_set: true, mine: false, detail: "busy", enabled: true, tz: "Asia/Shanghai", synced_at: now - 180_000, sync_state: "ok", sync_error: null, gone: false },
  ],
}

async function run({ width, scheme, lang }) {
  let capsChat = ["msg.receive"]
  let pausedChat = false
  let chanState = {
    connection_id: "con_29eaf",
    mode: "self",
    permissions: null,
    persona: null,
    rules: [{ when: { kind: "all" }, act: "record" }],
    trigger: { on: false, words: ["/ai", "/bot"], where: ["*"], who: ["me"], reply: "thread", mark: true, ignore_prefixes: [] },
    receive: null,
    send_delay_s: null,
    send_delay_default_s: 10,
    ai_mark: true,
  }
  const patches = []
  const channelPatches = []
  const errors = []
  const page = await browser.newPage({ locale: lang, viewport: { width, height: 960 }, colorScheme: scheme, reducedMotion: "reduce" })
  page.setDefaultTimeout(10000)
  page.on("pageerror", (e) => errors.push(e.message))
  await page.addInitScript((l) => localStorage.setItem("steve-lang", l), lang)

  await page.route("**/*", async (route) => {
    const req = route.request(), u = new URL(req.url())
    if (u.origin !== base) return route.abort("blockedbyclient")
    if (!u.pathname.startsWith("/api/")) return route.continue()
    const m = req.method(), p = u.pathname.slice(4)
    const json = (v, status = 200) => route.fulfill({ status, contentType: "application/json", body: JSON.stringify(v) })

    if (p === "/connections/integrations" && m === "GET") return json(makeFixture(capsChat, pausedChat))
    if (p === "/connections/con_29eaf" && m === "PATCH") {
      const body = req.postDataJSON()
      patches.push(body)
      if (Array.isArray(body?.caps)) capsChat = [...body.caps]
      if (typeof body?.paused === "boolean") pausedChat = body.paused
      return json({ id: "con_29eaf", status: pausedChat ? "paused" : "ok", caps: capsChat })
    }
    if (p === "/channels" && m === "GET") {
      return json({ accounts: [chanState] })
    }
    if (p === "/channels/con_29eaf" && m === "PATCH") {
      const body = req.postDataJSON()
      channelPatches.push(body)
      if (body?.trigger) chanState = { ...chanState, trigger: { ...chanState.trigger, ...body.trigger } }
      if (Array.isArray(body?.rules)) chanState = { ...chanState, rules: body.rules }
      if (typeof body?.ai_mark === "boolean") chanState = { ...chanState, ai_mark: body.ai_mark }
      if (body && "send_delay_s" in body) chanState = { ...chanState, send_delay_s: body.send_delay_s }
      return json(chanState)
    }
    if (p === "/connections" && m === "GET") {
      return json([
        { id: "con_29eaf", account_id: "acc_chat", adapter: "ext_ws", auth: "credential", status: pausedChat ? "paused" : "ok", caps: capsChat, available_caps: ["msg.receive", "msg.send_as_user"], health: okHealth, last_sync: now - 60_000, installed: true },
      ])
    }
    if (p === "/accounts/acc_chat" && m === "GET") {
      return json({ id: "acc_chat", system: { id: "feishu", name: "飞书 / Lark", kind: "im" }, party: { id: "p_me", name: "张明", type: "person", is_me: true }, kind: "personal", handle: "lark-1:id:u_100", display_name: "张明", verified: true, confidence: 1, source: "", source_label: "", connection: null, vault_items: [], revision: 1 })
    }
    if (p === "/spaces" && m === "GET") return json([])
    if (p === "/personas" && m === "GET") return json([])
    if (p === "/calendar/sources/con_43a8" && m === "GET") return json(calSource)
    if (p === "/me/contact" && m === "GET") return json({ id: "p_me", name: "张明", is_me: true, avatar: null })
    if (p.startsWith("/stewards/") && m === "GET") {
      return json({
        object: { object_type: "connection", object_id: p.split("/").at(-1), type_label: "Connection", name: "张明" },
        stewards: [{ role: "owner", status: "confirmed", person_id: "p_me", person_name: "张明", is_me: true }],
      })
    }
    return json({ error: "fixture" }, 404)
  })

  const fits = async (label) =>
    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true, `overflow on ${label} (${width}/${scheme}/${lang})`)
  const shot = async (name) => {
    if (shots && width === 1440 && scheme === "light" && lang === "zh-CN") {
      await page.screenshot({ path: `${shots}/${name}.png`, fullPage: true })
    }
  }

  try {
    const q = scheme === "dark" ? "?dark" : ""
    await page.goto(`${base}/test/fixtures/connections-by-domain.html${q}#/integrations`)
    await page.locator('[data-domain-section="im"]').waitFor()
    await page.locator('[data-domain-section="calendar"]').waitFor()
    await page.locator('[data-domain-section="repo"]').waitFor()

    // Split Feishu connections land in their own domains without cross-contamination.
    assert.equal(await page.locator('[data-domain-section="im"] [data-connection-row="con_29eaf"]').count(), 1)
    assert.equal(await page.locator('[data-domain-section="im"] [data-connection-row="con_43a8"]').count(), 0)
    assert.equal(await page.locator('[data-domain-section="calendar"] [data-connection-row="con_43a8"]').count(), 1)
    assert.equal(await page.locator('[data-domain-section="calendar"] [data-connection-row="con_29eaf"]').count(), 0)

    // Healthy rows render ZERO attention/status badges; abnormal row renders its warning badge.
    assert.equal(await page.locator('[data-connection-row="con_29eaf"] [data-conn-attention]').count(), 0)
    assert.equal(await page.locator('[data-connection-row="con_43a8"] [data-conn-attention]').count(), 0)
    assert.equal(await page.locator('[data-connection-row="con_gh"] [data-conn-attention]').count(), 0)
    assert.equal(await page.locator('[data-connection-row="con_bot"] [data-conn-attention="missing"]').count(), 1)

    // Mail is cleanly in unconnected domains; generic ext_ws ghost card never appears.
    assert.equal(await page.locator('[data-unconnected-domain="mail"]').count(), 1)
    assert.equal(await page.getByText("其他聊天工具").count(), 0)
    await fits("overview-domain")
    await shot("after-01-connections-by-domain")

    // Switch to By Account view and verify deduplicated list.
    await page.locator('[data-view-opt="account"]').click()
    await page.locator('[data-connections-view="account"]').waitFor()
    assert.equal(await page.locator("[data-account-row]").count(), 5)
    await fits("overview-account")
    await shot("after-02-connections-by-account")

    // Switch back to By Domain and open calendar-only Feishu connection detail.
    await page.locator('[data-view-opt="domain"]').click()
    await page.locator('[data-domain-section="calendar"] [data-connection-row="con_43a8"] [data-row-cover]').click()
    await page.locator('[data-connection-detail="con_43a8"]').waitFor()
    await page.locator('[data-calendar-section="con_43a8"]').waitFor()
    assert.equal(await page.locator('[data-detail-section="calendar"]').count(), 1)
    assert.equal(await page.locator('[data-detail-section="im"]').count(), 0, "calendar-only connection must never render IM section")
    assert.equal(await page.locator("[data-channel-settings]").count(), 0, "calendar-only connection must never render channel settings")
    assert.equal(await page.locator("[data-bot-trigger]").count(), 0, "calendar-only connection must never render trigger switch")
    assert.equal(await page.locator("[data-trigger-words]").count(), 0, "calendar-only connection must never render trigger prefixes")
    assert.equal(await page.locator('[data-linked-card="calendar"]').count(), 1)
    assert.equal(await page.locator('[data-connection-detail="con_43a8"] [data-conn-attention]').count(), 0)
    await fits("detail-calendar")
    await shot("after-03-detail-calendar-only")

    // Open IM-only Feishu connection detail: trigger prefixes are visible & editable even while trigger is OFF.
    await page.goto(`${base}/test/fixtures/connections-by-domain.html${q}#/integrations/connections/con_29eaf?focus=im`)
    await page.locator('[data-connection-detail="con_29eaf"]').waitFor()
    await page.locator('[data-bot-trigger="off"]').waitFor()
    await page.locator('[data-trigger-word-chip="/ai"]').waitFor()
    await page.locator('[data-trigger-word-chip="/bot"]').waitFor()
    assert.equal(await page.locator('[data-detail-section="im"]').count(), 1)
    assert.equal(await page.locator('[data-detail-section="calendar"]').count(), 0, "IM-only connection must not render Calendar section")
    assert.equal(await page.locator('[data-linked-card="im"]').count(), 1)

    // Add a trigger prefix without leading slash while trigger is still OFF, then remove /ai.
    await page.locator("[data-trigger-word-input]").fill("steve")
    await page.locator("[data-trigger-word-add]").click()
    await page.locator('[data-trigger-word-chip="/steve"]').waitFor()
    assert.ok(channelPatches.some((b) => JSON.stringify(b?.trigger?.words) === JSON.stringify(["/ai", "/bot", "/steve"])))
    await page.locator('[data-trigger-word-remove="/ai"]').click()
    await page.locator('[data-trigger-word-chip="/ai"]').waitFor({ state: "detached" })
    assert.ok(channelPatches.some((b) => JSON.stringify(b?.trigger?.words) === JSON.stringify(["/bot", "/steve"])))

    // Toggle command trigger ON, toggle [AI] mark OFF, and adjust reply style inside More trigger settings.
    await page.locator("[data-trigger-on]").click()
    await page.locator('[data-bot-trigger="on"]').waitFor()
    assert.ok(channelPatches.some((b) => b?.trigger?.on === true))

    await page.locator("[data-detail-ai-mark]").click()
    await page.waitForFunction(() => {
      const el = document.querySelector("[data-detail-ai-mark]")
      return el?.checked === false && !el?.disabled
    })
    assert.ok(channelPatches.some((b) => b?.ai_mark === false))

    // Toggle msg.send_as_user capability live.
    const sendToggle = page.locator('[data-cap-toggle="msg.send_as_user"]')
    await sendToggle.waitFor()
    await sendToggle.click()
    await page.waitForFunction(() => {
      const el = document.querySelector('[data-cap-toggle="msg.send_as_user"]')
      return (el?.checked === true || el?.getAttribute("aria-checked") === "true") && !el?.disabled
    })
    assert.ok(patches.some((b) => Array.isArray(b.caps) && b.caps.includes("msg.send_as_user")))
    await fits("detail-im")
    await shot("after-04-detail-im")

    // Expand More trigger settings and verify reply style update + zero overflow.
    await page.locator("[data-trigger-more-toggle] button").click()
    await page.locator('[data-trigger-reply="thread"]').waitFor()
    await page.locator('[data-trigger-reply] [data-seg="quote"]').click()
    await page.locator('[data-trigger-reply="quote"]').waitFor()
    assert.ok(channelPatches.some((b) => b?.trigger?.reply === "quote"))
    await fits("detail-im-advanced")

    assert.deepEqual(errors, [])
  } finally {
    await page.close()
  }
}

try {
  await run({ width: 1440, scheme: "light", lang: "zh-CN" })
  await run({ width: 390, scheme: "dark", lang: "en" })
  console.log("connections-by-domain ok")
} finally {
  await browser.close()
}
