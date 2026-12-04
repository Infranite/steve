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

function makeFixture(capsChat, pausedChat, capsCal, capsGh) {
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
    caps: [...capsCal],
    available_caps: ["cal.read"],
    capabilities: [
      { area: "calendar", state: capsCal.includes("cal.read") ? "on" : "off", missing_scopes: [], suggested_scopes: [], caps: capsCal.includes("cal.read") ? ["cal.read"] : [] },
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
    caps: [...capsGh],
    available_caps: ["repo.read", "repo.write"],
    capabilities: [
      { area: "repo", state: capsGh.length > 0 ? "on" : "off", missing_scopes: [], suggested_scopes: [], caps: [...capsGh] },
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
    detail: {
      app_id: "cli_demo",
      domain: "feishu",
      app_name: "值班助手",
      console_url: "https://open.feishu.cn/app/cli_demo",
      permissions_url: "https://open.feishu.cn/app/cli_demo/auth",
      publish_url: "https://open.feishu.cn/app/cli_demo/version",
      missing: [{ scope: "im:chat:readonly", purpose: "群信息", level: "required", status: "missing" }],
    },
    linked: [{ domain: "im", count: 5, href: "#/channels/acc/con_bot" }],
  }
  const feishuSelf = {
    id: "con_feishu_me",
    account_id: "acc_feishu_me",
    adapter: "feishu_user",
    adapter_name: "飞书个人授权",
    provider: "feishu",
    provider_name: "飞书 / Lark",
    identity: "self",
    name: "张明（原生）",
    handle: "ou_me_1",
    status: "ok",
    installed: true,
    health: okHealth,
    last_sync: now - 120_000,
    caps: ["msg.receive"],
    available_caps: ["msg.receive", "msg.send_as_user"],
    capabilities: [
      { area: "channel", state: "on", missing_scopes: [], suggested_scopes: [], caps: ["msg.receive"] },
      { area: "send_as_you", state: "missing", missing_scopes: ["im:message.send_as_user"], suggested_scopes: [], caps: [] },
    ],
    detail: {
      app_connection: "con_bot",
      requested: ["im:message.send_as_user"],
      granted: [],
      missing: [{ scope: "im:message.send_as_user", purpose: "以你的名义发消息", level: "required", status: "missing" }],
    },
    linked: [{ domain: "im", count: 3, href: "#/channels/acc/con_feishu_me" }],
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
        adapters: [
          { id: "feishu_app", name: "机器人", identity: "bot", auth: "credential", device: false, capabilities: [], pairing: null, channel: null },
          { id: "feishu_user", name: "你本人", identity: "self", auth: "oauth", device: true, capabilities: [], pairing: { with: ["feishu_app"], required: true }, channel: null },
        ],
        areas: [{ area: "channel", state: "supported" }, { area: "calendar", state: "supported" }],
        connections: [openlarkChat, botWarn, feishuSelf, openlarkCal],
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
      { id: "con_bot", provider: "feishu", provider_name: "飞书 / Lark", name: "值班助手", status: "ok", missing: 2, identities: [{ kind: "steve", connection: botWarn }, { kind: "you", connection: feishuSelf }] },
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
  let capsCal = ["cal.read"]
  let capsGh = ["repo.read"]
  let pausedChat = false
  let failNextTriggerPatch = false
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
  const ghPatches = []
  const calPatches = []
  const channelPatches = []
  const errors = []
  let pluginLoads = 0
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

    if (p === "/connections/integrations" && m === "GET") return json(makeFixture(capsChat, pausedChat, capsCal, capsGh))
    if (p === "/plugins" && m === "GET") { pluginLoads++; return json({ target: "fixture", owner: false, stores: [] }) }
    if (p === "/connections/con_29eaf" && m === "PATCH") {
      const body = req.postDataJSON()
      patches.push(body)
      if (Array.isArray(body?.caps)) capsChat = [...body.caps]
      if (typeof body?.paused === "boolean") pausedChat = body.paused
      return json({ id: "con_29eaf", status: pausedChat ? "paused" : "ok", caps: capsChat })
    }
    if (p === "/connections/con_43a8" && m === "PATCH") {
      const body = req.postDataJSON()
      calPatches.push(body)
      if (Array.isArray(body?.caps)) capsCal = [...body.caps]
      return json({ id: "con_43a8", status: "ok", caps: capsCal })
    }
    if (p === "/connections/con_gh" && m === "PATCH") {
      const body = req.postDataJSON()
      ghPatches.push(body)
      if (Array.isArray(body?.caps)) capsGh = [...body.caps]
      return json({ id: "con_gh", status: "ok", caps: capsGh })
    }
    if (p === "/channels" && m === "GET") {
      return json({ accounts: [chanState] })
    }
    if (p === "/channels/con_29eaf" && m === "PATCH") {
      if (failNextTriggerPatch) {
        failNextTriggerPatch = false
        return json({ error: "save failed" }, 500)
      }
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
    // Workspace already has a live bot connection for this provider -> IM section stays quiet.
    assert.equal(await page.locator('[data-domain-section="im"] [data-add-bot-provider="feishu"]').count(), 0)

    // Mail is cleanly in unconnected domains; generic ext_ws ghost card never appears.
    assert.equal(await page.locator('[data-unconnected-domain="mail"]').count(), 1)
    assert.equal(await page.getByText("其他聊天工具").count(), 0)
    assert.equal(pluginLoads, 1, "overview loads /api/plugins once")
    await fits("overview-domain")
    await shot("after-01-connections-by-domain")

    // Switch to By Account view and verify deduplicated list.
    await page.locator('[data-view-opt="account"]').click()
    await page.locator('[data-connections-view="account"]').waitFor()
    assert.equal(await page.locator("[data-account-row]").count(), 6)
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

    // Calendar-only ext_ws connection exposes cal.read toggle and persists via PATCH.
    const calToggle = page.locator('[data-cap-toggle="cal.read"]')
    await calToggle.waitFor()
    await calToggle.click()
    await page.waitForFunction(() => {
      const el = document.querySelector('[data-cap-toggle="cal.read"]')
      return (el?.checked === false || el?.getAttribute("aria-checked") === "false") && !el?.disabled
    })
    assert.deepEqual(calPatches.at(-1)?.caps, [])
    await calToggle.click()
    await page.waitForFunction(() => {
      const el = document.querySelector('[data-cap-toggle="cal.read"]')
      return (el?.checked === true || el?.getAttribute("aria-checked") === "true") && !el?.disabled
    })
    assert.deepEqual(calPatches.at(-1)?.caps, ["cal.read"])
    await fits("detail-calendar")
    await shot("after-03-detail-calendar-only")

    // Read-only GitHub connection splits repo.read & repo.write: off->on never escalates to repo.write.
    await page.goto(`${base}/test/fixtures/connections-by-domain.html${q}#/integrations/connections/con_gh?focus=repo`)
    await page.locator('[data-connection-detail="con_gh"]').waitFor()
    const repoRead = page.locator('[data-cap-toggle="repo.read"]')
    const repoWrite = page.locator('[data-cap-toggle="repo.write"]')
    await repoRead.waitFor()
    await repoWrite.waitFor()
    const isChecked = (sel) => page.evaluate((s) => {
      const el = document.querySelector(s)
      return el?.checked === true || el?.getAttribute("aria-checked") === "true"
    }, sel)
    assert.equal(await isChecked('[data-cap-toggle="repo.read"]'), true)
    assert.equal(await isChecked('[data-cap-toggle="repo.write"]'), false)
    await repoRead.click()
    await page.waitForFunction(() => {
      const el = document.querySelector('[data-cap-toggle="repo.read"]')
      return (el?.checked === false || el?.getAttribute("aria-checked") === "false") && !el?.disabled
    })
    assert.deepEqual(ghPatches.at(-1)?.caps, [])
    await repoRead.click()
    await page.waitForFunction(() => {
      const el = document.querySelector('[data-cap-toggle="repo.read"]')
      return (el?.checked === true || el?.getAttribute("aria-checked") === "true") && !el?.disabled
    })
    assert.deepEqual(ghPatches.at(-1)?.caps, ["repo.read"])
    assert.equal(ghPatches.some((b) => Array.isArray(b.caps) && b.caps.includes("repo.write")), false)
    await fits("detail-gh-readonly")

    // Native Feishu personal connection falls back to paired app's console_url and grant link.
    await page.goto(`${base}/test/fixtures/connections-by-domain.html${q}#/integrations/connections/con_feishu_me`)
    await page.locator('[data-connection-detail="con_feishu_me"]').waitFor()
    assert.equal(await page.locator('a[href="https://open.feishu.cn/app/cli_demo"]').count(), 1, "toolbar console link must resolve via paired app")
    assert.equal(await page.locator("[data-user-grant-link]").count(), 1, "UserPermissionsBlock must show console grant link via paired app")
    await fits("detail-feishu-self")

    // Open IM-only Feishu connection detail: trigger prefixes are visible & editable even while trigger is OFF.
    await page.goto(`${base}/test/fixtures/connections-by-domain.html${q}#/integrations/connections/con_29eaf?focus=im`)
    await page.locator('[data-connection-detail="con_29eaf"]').waitFor()
    await page.locator('[data-bot-trigger="off"]').waitFor()
    await page.locator('[data-trigger-word-chip="/ai"]').waitFor()
    await page.locator('[data-trigger-word-chip="/bot"]').waitFor()
    assert.equal(await page.locator('[data-detail-section="im"]').count(), 1)
    assert.equal(await page.locator('[data-detail-section="calendar"]').count(), 0, "IM-only connection must not render Calendar section")
    assert.equal(await page.locator('[data-linked-card="im"]').count(), 1)

    // Failed trigger word save preserves user input instead of clearing it.
    failNextTriggerPatch = true
    await page.locator("[data-trigger-word-input]").fill("keepme")
    await page.locator("[data-trigger-word-add]").click()
    await page.waitForFunction(() => !document.querySelector("[data-trigger-word-input]")?.disabled)
    assert.equal(await page.locator("[data-trigger-word-input]").inputValue(), "keepme")
    assert.equal(await page.locator('[data-trigger-word-chip="/keepme"]').count(), 0)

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

    assert.equal(pluginLoads, 1, "connection detail pages and cap toggles must not fetch /api/plugins")

    // With both a native bot connection and an installed openlark self plugin, Bot section keeps
    // existing bot card visible and collapses extra guide behind [data-add-another], separated from Self.
    await page.goto(`${base}/test/fixtures/connections-by-domain.html${q}#/integrations/feishu`)
    await page.locator('[data-provider-page="feishu"]').waitFor()
    // When /api/plugins has no installed plugin for feishu, openlark selfInstallations alone triggers split.
    await page.locator('[data-provider-section="bot"][data-bot-expanded="false"]').waitFor()
    assert.equal(await page.locator('[data-provider-section="bot"] [data-installation="con_bot"]').count(), 1)
    assert.equal(await page.locator('[data-provider-section="bot"] [data-add-another]').count(), 1)
    assert.equal(await page.locator('[data-provider-section="bot"] [data-feishu-bot]').count(), 0)
    await page.locator('[data-provider-section="self"] [data-installation="con_29eaf"]').waitFor()
    assert.equal(await page.locator('[data-provider-section="self"] [data-installation="con_bot"]').count(), 0)

    assert.deepEqual(errors, [])
  } finally {
    await page.close()
  }
}

async function runProdNoBotFeishu({ width, scheme, lang }) {
  const errors = []
  const page = await browser.newPage({ locale: lang, viewport: { width, height: 960 }, colorScheme: scheme, reducedMotion: "reduce" })
  page.setDefaultTimeout(10000)
  page.on("pageerror", (e) => errors.push(e.message))
  await page.addInitScript((l) => localStorage.setItem("steve-lang", l), lang)

  const selfConn = {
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
    status: "ok",
    installed: true,
    health: okHealth,
    last_sync: now - 60_000,
    caps: ["msg.receive", "msg.send_as_user", "directory.read", "cal.read"],
    available_caps: ["msg.receive", "msg.send_as_user", "directory.read", "cal.read"],
    capabilities: [
      { area: "channel", state: "on", missing_scopes: [], suggested_scopes: [], caps: ["msg.receive"] },
      { area: "send_as_you", state: "on", missing_scopes: [], suggested_scopes: [], caps: ["msg.send_as_user"] },
      { area: "directory", state: "on", missing_scopes: [], suggested_scopes: [], caps: ["directory.read"] },
      { area: "calendar", state: "on", missing_scopes: [], suggested_scopes: [], caps: ["cal.read"] },
    ],
    owner: { party_id: "p_me", name: "张明", is_me: true },
    linked: [
      { domain: "im", count: 253, href: "#/channels/acc/con_29eaf" },
      { domain: "calendar", count: 19, active: 6, href: "#/calendar" },
    ],
  }
  const gh1 = {
    id: "con_gh_1",
    account_id: "acc_gh_1",
    adapter: "github_app",
    adapter_name: "GitHub App",
    provider: "github",
    provider_name: "GitHub",
    identity: "app",
    name: "acme-org",
    handle: "acme-org",
    status: "ok",
    installed: true,
    health: okHealth,
    last_sync: now - 120_000,
    caps: ["repo.read", "repo.write", "events"],
    available_caps: ["repo.read", "repo.write", "events"],
    capabilities: [{ area: "repo", state: "on", missing_scopes: [], suggested_scopes: [], caps: ["repo.read", "repo.write", "events"] }],
    owner: { party_id: "p_me", name: "张明", is_me: true },
    linked: [{ domain: "repo", count: 4, active: 2, href: "#/github" }],
  }
  const gh2 = { ...gh1, id: "con_gh_2", account_id: "acc_gh_2", name: "dev-user", handle: "dev-user" }
  const prodIntegrations = {
    areas: [
      { id: "channel", label: "渠道" },
      { id: "send_as_you", label: "代你发送" },
      { id: "directory", label: "通讯录" },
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
        adapters: [
          { id: "feishu_app", name: "机器人", identity: "bot", auth: "credential", device: false, capabilities: [], pairing: null, channel: null },
          { id: "feishu_user", name: "你本人", identity: "self", auth: "oauth", device: true, capabilities: [], pairing: { with: ["feishu_app"], required: true }, channel: null },
        ],
        areas: [{ area: "channel", state: "supported" }, { area: "send_as_you", state: "supported" }],
        connections: [selfConn],
      },
      {
        id: "github",
        name: "GitHub",
        status: "supported",
        adapters: [{ id: "github_app", name: "GitHub App", identity: "app", auth: "managed", device: false, capabilities: [], pairing: null, channel: null }],
        areas: [{ area: "repo", state: "supported" }],
        connections: [gh1, gh2],
      },
      {
        id: "mail",
        name: "邮箱",
        status: "supported",
        adapters: [{ id: "imap", name: "IMAP", identity: "account", auth: "credential", device: false, capabilities: [], pairing: null, channel: null }],
        areas: [{ area: "mail", state: "supported" }],
        connections: [],
      },
    ],
    installations: [
      { id: "con_29eaf", provider: "feishu", provider_name: "飞书 / Lark", name: "张明", status: "ok", missing: 0, identities: [{ kind: "you", connection: selfConn }] },
      { id: "con_gh_1", provider: "github", provider_name: "GitHub", name: "acme-org", status: "ok", missing: 0, identities: [{ kind: "steve", connection: gh1 }] },
      { id: "con_gh_2", provider: "github", provider_name: "GitHub", name: "dev-user", status: "ok", missing: 0, identities: [{ kind: "steve", connection: gh2 }] },
    ],
  }
  const prodPlugins = {
    target: "aarch64-apple-darwin",
    owner: true,
    stores: [
      {
        id: "official",
        name: { en: "Official plugins", "zh-CN": "官方插件库" },
        checked: now - 60_000,
        official: true,
        private: false,
        error: null,
        plugins: [
          {
            id: "openlark",
            kind: "provider",
            platform: "feishu",
            platform_name: { en: "Feishu / Lark", "zh-CN": "飞书 / Lark" },
            identities: ["self"],
            name: { en: "Feishu / Lark as you", "zh-CN": "飞书（以你的身份）" },
            summary: { en: "Unified Feishu / Lark provider", "zh-CN": "统一飞书 Provider 插件" },
            homepage: null,
            config: [
              { key: "gateway_url", label: { en: "Gateway address", "zh-CN": "网关地址" }, required: true, secret: false },
              { key: "gateway_token", label: { en: "Gateway credential", "zh-CN": "网关凭据" }, required: true, secret: true },
            ],
            latest: "0.3.0",
            listed: true,
            unsupported: null,
            available: true,
            installed: { version: "0.3.0", installed: now - 3600_000, config: [] },
            update: false,
            versions: [{ version: "0.3.0", released_at: now - 3600_000, protocol: 2, available: true, cached: true }],
            connections: [{ instance: "inst_1", connection: "con_29eaf", status: { state: "running", pid: 4321 } }],
          },
        ],
      },
    ],
  }

  await page.route("**/*", async (route) => {
    const req = route.request(), u = new URL(req.url())
    if (u.origin !== base) return route.abort("blockedbyclient")
    if (!u.pathname.startsWith("/api/")) return route.continue()
    const m = req.method(), p = u.pathname.slice(4)
    const json = (v, status = 200) => route.fulfill({ status, contentType: "application/json", body: JSON.stringify(v) })
    if (p === "/connections/integrations" && m === "GET") return json(prodIntegrations)
    if (p === "/plugins" && m === "GET") return json(prodPlugins)
    if (p === "/channels" && m === "GET") {
      return json({
        accounts: [{
          connection_id: "con_29eaf",
          mode: "self",
          permissions: null,
          persona: null,
          rules: [{ when: { kind: "all" }, act: "record" }],
          trigger: { on: true, words: ["/steve"], where: ["*"], who: ["me"], reply: "thread", mark: true, ignore_prefixes: [] },
          receive: "stream",
          send_delay_s: null,
          send_delay_default_s: 10,
          ai_mark: true,
        }],
      })
    }
    if (p === "/connections" && m === "GET") {
      return json([{ id: "con_29eaf", account_id: "acc_chat", adapter: "ext_ws", auth: "credential", status: "ok", caps: selfConn.caps, available_caps: selfConn.available_caps, health: okHealth, last_sync: now - 60_000, installed: true }])
    }
    if (p === "/accounts/acc_chat" && m === "GET") {
      return json({ id: "acc_chat", system: { id: "feishu", name: "飞书 / Lark", kind: "im" }, party: { id: "p_me", name: "张明", type: "person", is_me: true }, kind: "personal", handle: "lark-1:id:u_100", display_name: "张明", verified: true, confidence: 1, source: "", source_label: "", connection: null, vault_items: [], revision: 1 })
    }
    if (p === "/connections/adapters" && m === "GET") return json([{ id: "feishu_app", name: "飞书应用机器人", auth: "credential", fields: [] }])
    if (p === "/spaces" || p === "/personas" || p === "/channels/cleanup/leftovers") return json([])
    if (p === "/channels/feishu/registrations/current") return json(null)
    if (p === "/calendar/sources/con_29eaf") return json({ connection_id: "con_29eaf", adapter: "ext_ws", status: "ok", features: [], ics: null, calendars: [] })
    if (p === "/me/contact") return json({ id: "p_me", name: "张明", is_me: true, avatar: null })
    if (p.startsWith("/stewards/")) {
      return json({ object: { object_type: "connection", object_id: p.split("/").at(-1), type_label: "Connection", name: "张明" }, stewards: [{ role: "owner", status: "confirmed", person_id: "p_me", person_name: "张明", is_me: true }] })
    }
    return json({ error: "fixture" }, 404)
  })

  const fits = async (label) =>
    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true, `overflow on ${label} (${width}/${scheme}/${lang})`)

  try {
    const q = scheme === "dark" ? "?dark" : ""
    await page.goto(`${base}/test/fixtures/connections-by-domain.html${q}#/integrations`)
    const imAddBot = page.locator('[data-domain-section="im"] [data-add-bot-provider="feishu"]', {
      hasText: lang === "en" ? /Add 飞书 \/ Lark bot/ : /添加 飞书 \/ Lark 机器人/,
    })
    await imAddBot.waitFor()
    await fits("prod-overview")

    await page.locator('[data-domain-section="im"] [data-add-bot-go="feishu"]').click()
    await page.locator('[data-provider-page="feishu"]').waitFor()
    assert.equal(await page.evaluate(() => location.hash), "#/integrations/feishu")

    const botSection = page.locator('[data-provider-section="bot"][data-bot-expanded="true"]', {
      hasText: lang === "en" ? /Bot \(built-in 飞书 \/ Lark app\)/ : /机器人（内置 飞书 \/ Lark 应用）/,
    })
    await botSection.waitFor()
    // Built-in bot entry must be visible immediately without expanding any disclosure.
    assert.equal(await botSection.locator("[data-feishu-bot]").count(), 1)
    assert.equal(await botSection.locator("[data-add-another]").count(), 0)

    const selfSection = page.locator('[data-provider-section="self"]', {
      hasText: lang === "en" ? /As you \(via installed plugin\)/ : /以你的身份（通过已安装的插件）/,
    })
    await selfSection.waitFor()
    assert.equal(await selfSection.locator('[data-installation="con_29eaf"]').count(), 1)
    assert.equal(await selfSection.locator('[data-provider-plugins] [data-integrations-plugin="openlark"]').count(), 1)
    assert.equal(await selfSection.locator("[data-feishu-bot]").count(), 0)
    await fits("prod-feishu-provider")
    assert.deepEqual(errors, [])
  } finally {
    await page.close()
  }
}

try {
  await run({ width: 1440, scheme: "light", lang: "zh-CN" })
  await run({ width: 390, scheme: "dark", lang: "en" })
  await runProdNoBotFeishu({ width: 1280, scheme: "light", lang: "zh-CN" })
  await runProdNoBotFeishu({ width: 390, scheme: "dark", lang: "en" })
  console.log("connections-by-domain ok")
} finally {
  await browser.close()
}
