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
    linked: [{ domain: "repo", count: 4, active: 4, href: "#/settings/connections/github" }],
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
    await page.goto(`${base}/test/fixtures/connections-by-domain.html${q}#/settings/connections`)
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
    await page.goto(`${base}/test/fixtures/connections-by-domain.html${q}#/settings/connections/connections/con_gh?focus=repo`)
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
    await page.goto(`${base}/test/fixtures/connections-by-domain.html${q}#/settings/connections/connections/con_feishu_me`)
    await page.locator('[data-connection-detail="con_feishu_me"]').waitFor()
    assert.equal(await page.locator('a[href="https://open.feishu.cn/app/cli_demo"]').count(), 1, "toolbar console link must resolve via paired app")
    assert.equal(await page.locator("[data-user-grant-link]").count(), 1, "UserPermissionsBlock must show console grant link via paired app")
    await fits("detail-feishu-self")

    // Open IM-only Feishu connection detail: trigger prefixes are visible & editable even while trigger is OFF.
    await page.goto(`${base}/test/fixtures/connections-by-domain.html${q}#/settings/connections/connections/con_29eaf?focus=im`)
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
    await page.goto(`${base}/test/fixtures/connections-by-domain.html${q}#/settings/connections/feishu`)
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
  let delayPersonasMs = 0, personasCalls = 0, personasInFlight = 0, maxPersonasInFlight = 0
  let resolveAllPersonas = []
  const waitPersonasIdle = () => new Promise((r) => {
    if (personasInFlight === 0) return r()
    resolveAllPersonas.push(r)
  })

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
    linked: [{ domain: "repo", count: 4, active: 2, href: "#/settings/connections/github" }],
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
    if (p === "/spaces" || p === "/channels/cleanup/leftovers") return json([])
    if (p === "/personas") {
      personasCalls++
      personasInFlight++
      maxPersonasInFlight = Math.max(maxPersonasInFlight, personasInFlight)
      try {
        if (delayPersonasMs > 0) await new Promise((r) => setTimeout(r, delayPersonasMs))
        return json([])
      } finally {
        personasInFlight--
        if (personasInFlight === 0) for (const fn of resolveAllPersonas.splice(0)) fn()
      }
    }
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
    await page.goto(`${base}/test/fixtures/connections-by-domain.html${q}#/settings/connections`)
    const imAddBot = page.locator('[data-domain-section="im"] [data-add-bot-provider="feishu"]', {
      hasText: lang === "en" ? /Add 飞书 \/ Lark bot/ : /添加 飞书 \/ Lark 机器人/,
    })
    await imAddBot.waitFor()
    await fits("prod-overview")

    await page.locator('[data-domain-section="im"] [data-add-bot-go="feishu"]').click()
    await page.locator('[data-provider-page="feishu"]').waitFor()
    assert.equal(await page.evaluate(() => location.hash), "#/settings/connections/feishu")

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
    if (width === 1280) {
      await waitPersonasIdle()
      delayPersonasMs = 700
      personasCalls = 0
      maxPersonasInFlight = 0
      for (let i = 0; i < 3; i++) {
        await page.evaluate((idx) => {
          window.dispatchEvent(new CustomEvent("fixture-hub-event", { detail: { type: "channel", id: "con_29eaf" } }))
        }, i)
        await page.waitForTimeout(250)
      }
      await page.waitForTimeout(300)
      await waitPersonasIdle()
      delayPersonasMs = 0
      assert.ok(maxPersonasInFlight <= 1, `ProviderView /personas max in-flight must be <= 1, got ${maxPersonasInFlight}`)
      assert.ok(personasCalls <= 2, `ProviderView rapid channel burst must coalesce to <= 2 /personas calls, got ${personasCalls}`)
    }
    assert.deepEqual(errors, [])
  } finally {
    await page.close()
  }
}

async function runDataPlaneQuietAndConfigRefresh() {
  const errors = []
  const page = await browser.newPage({ locale: "zh-CN", viewport: { width: 1280, height: 960 }, colorScheme: "light", reducedMotion: "reduce" })
  page.setDefaultTimeout(10000)
  page.on("pageerror", (e) => errors.push(e.message))
  await page.addInitScript(() => localStorage.setItem("steve-lang", "zh-CN"))

  let counts = {}
  let inFlight = {}
  let maxInFlight = {}
  let delayPersonasMs = 0
  let personasGate = null
  let resolveIdle = []
  let countWaiters = []
  const resetCounts = () => {
    counts = {}
    maxInFlight = {}
  }
  const checkCountWaiters = () => {
    const remaining = []
    for (const w of countWaiters) {
      if ((counts[w.key] ?? 0) >= w.target && (inFlight[w.key] ?? 0) === 0) w.resolve()
      else remaining.push(w)
    }
    countWaiters = remaining
  }
  const waitForCount = (key, target) => new Promise((resolve) => {
    if ((counts[key] ?? 0) >= target && (inFlight[key] ?? 0) === 0) return resolve()
    countWaiters.push({ key, target, resolve })
  })
  const waitIdle = async () => {
    while (true) {
      if (Object.values(inFlight).some((n) => n > 0)) {
        await new Promise((r) => resolveIdle.push(r))
      }
      await page.evaluate(() => new Promise((r) => requestAnimationFrame(() => setTimeout(r, 0))))
      if (!Object.values(inFlight).some((n) => n > 0)) return
    }
  }
  const bump = (key) => {
    counts[key] = (counts[key] ?? 0) + 1
    inFlight[key] = (inFlight[key] ?? 0) + 1
    maxInFlight[key] = Math.max(maxInFlight[key] ?? 0, inFlight[key])
  }
  const done = (key) => {
    inFlight[key] = Math.max(0, (inFlight[key] ?? 1) - 1)
    checkCountWaiters()
    if (Object.values(inFlight).every((n) => n === 0)) {
      for (const fn of resolveIdle.splice(0)) fn()
    }
  }
  const emitEvents = async (evs) => {
    await page.evaluate((list) => {
      for (const detail of list) {
        window.dispatchEvent(new CustomEvent("fixture-hub-event", { detail }))
      }
    }, evs)
  }

  const integrationsData = makeFixture(["msg.receive"], false, ["cal.read"], ["repo.read"])
  await page.route("**/*", async (route) => {
    const req = route.request(), u = new URL(req.url())
    if (u.origin !== base) return route.abort("blockedbyclient")
    if (!u.pathname.startsWith("/api/")) return route.continue()
    const m = req.method(), p = u.pathname.slice(4)
    const key = p + (u.search || "")
    const json = (v, status = 200) => route.fulfill({ status, contentType: "application/json", body: JSON.stringify(v) })

    bump(key)
    try {
      if (p === "/connections/integrations" && m === "GET") return await json(integrationsData)
      if (p === "/plugins" && m === "GET") return await json({ target: "fixture", owner: false, stores: [] })
      if (p === "/channels" && m === "GET") {
        return await json({
          accounts: [
            {
              connection_id: "con_29eaf",
              mode: "self",
              permissions: null,
              persona: null,
              rules: [{ when: { kind: "all" }, act: "record" }],
              trigger: { on: false, words: ["/ai"], where: ["*"], who: ["me"], reply: "thread", mark: true, ignore_prefixes: [] },
              receive: "stream",
              send_delay_s: null,
              send_delay_default_s: 10,
              ai_mark: true,
            },
          ],
        })
      }
      if (p === "/spaces" && m === "GET") return await json([])
      if (p === "/personas" && m === "GET") {
        if (personasGate) {
          const gate = personasGate
          personasGate = null
          gate.markStarted()
          await gate.wait
        } else if (delayPersonasMs > 0) {
          await new Promise((r) => setTimeout(r, delayPersonasMs))
        }
        return await json([])
      }
      if (p === "/channels/cleanup/leftovers" && m === "GET") {
        return await json([{ account_id: "acc_leftover", name: "旧飞书账号", system_id: "feishu", spaces: 3, messages: 42 }])
      }
      if (p === "/calendar/sources/con_43a8" && m === "GET") return await json(calSource)
      if (p === "/connections" && m === "GET") {
        return await json([
          { id: "con_29eaf", account_id: "acc_chat", adapter: "ext_ws", auth: "credential", status: "ok", caps: ["msg.receive"], available_caps: ["msg.receive"], health: okHealth, last_sync: now - 60_000, installed: true },
          { id: "con_43a8", account_id: "acc_cal", adapter: "ext_ws", auth: "credential", status: "ok", caps: ["cal.read"], available_caps: ["cal.read"], health: okHealth, last_sync: now - 180_000, installed: true },
        ])
      }
      if (p === "/accounts/acc_chat" && m === "GET") {
        return await json({ id: "acc_chat", system: { id: "feishu", name: "飞书 / Lark", kind: "im" }, party: { id: "p_me", name: "张明", type: "person", is_me: true }, kind: "personal", handle: "lark-1:id:u_100", display_name: "张明", verified: true, confidence: 1, source: "", source_label: "", connection: null, vault_items: [], revision: 1 })
      }
      if (p === "/accounts" && m === "GET") {
        return await json([
          { id: "acc_chat", system: { id: "feishu", name: "飞书 / Lark", kind: "im" }, party: { id: "p_me", name: "张明", type: "person", is_me: true }, kind: "personal", handle: "lark-1:id:u_100", display_name: "张明", verified: true, confidence: 1, source: "", source_label: "", connection: { id: "con_29eaf", status: "ok", caps: ["msg.receive"], last_sync: now - 60_000 }, vault_items: [], revision: 1 },
        ])
      }
      if (p === "/match-rules" && m === "GET") {
        return await json([{ id: "r_1", family: "feishu", kind: "email_prefix", enabled: true, config: { same_org_only: true, exclude: ["noreply"], min_len: 4 }, updated: now - 3600_000 }])
      }
      if (p === "/systems" && m === "GET") {
        return await json([{ id: "feishu", name: "飞书 / Lark", kind: "im", family: "feishu", plugin: null, handle_rule: null, builtin: true }])
      }
      if (p === "/connections/adapters" && m === "GET") return await json([])
      if (p === "/github" && m === "GET") {
        return await json({
          apps: [],
          connections: [{ id: "con_gh", kind: "app", account: "acme-bot[bot]", target: "acme", status: "ok", health: okHealth }],
          repos: [{ id: "ghr_1", full_name: "acme/api", private: true, default_branch: "main", connection: { id: "con_gh", kind: "app", account: "acme-bot[bot]" }, project: null, ingest: "app", healthy: true, problem: null, last_delivery: now - 60_000, settings: {}, open_prs: 1, open_issues: 0, enabled: true, revision: 1 }],
          suggestions: [],
        })
      }
      if (p === "/me/contact" && m === "GET") return await json({ id: "p_me", name: "张明", is_me: true, avatar: null })
      if (p.startsWith("/stewards/") && m === "GET") {
        return await json({ object: { object_type: "connection", object_id: p.split("/").at(-1), type_label: "Connection", name: "张明" }, stewards: [{ role: "owner", status: "confirmed", person_id: "p_me", person_name: "张明", is_me: true }] })
      }
      return await json({ error: "fixture" }, 404)
    } finally {
      done(key)
    }
  })

  const dataPlaneBurst = [
    { type: "space", id: "sp_sync_1", kind: "data" },
    { type: "party", id: "pty_member_1" },
    { type: "party", id: "p_me" },
    { type: "account", id: "acc_member_1" },
    { type: "chan_message", id: "cm_sync_1", space_id: "sp_sync_1" },
    { type: "calendar", id: "cal_ev_1" },
    { type: "gh", id: "gh_pr_1" },
    { type: "mail", id: "mail_1" },
    { type: "patch", ops: [] },
  ]

  try {
    // 1. Settings overview (#/settings/connections?sections): integrations + GitHubReposSection + AccountsSummarySection
    await page.goto(`${base}/test/fixtures/connections-by-domain.html?sections#/settings/connections`)
    await page.locator('[data-domain-section="im"]').waitFor()
    await page.locator("[data-gh-repos-embed]").waitFor()
    await page.locator("[data-accounts-embed]").waitFor()
    await waitIdle()
    await page.waitForTimeout(100)
    resetCounts()

    for (let wave = 0; wave < 3; wave++) {
      await emitEvents(dataPlaneBurst)
      await page.waitForTimeout(450)
    }
    await page.waitForTimeout(700)
    await waitIdle()
    assert.deepEqual(counts, {}, `Overview must make 0 HTTP requests during data-plane sync, got ${JSON.stringify(counts)}`)

    // Config event: account_config -> refreshes integrations + AccountsSummarySection once
    resetCounts()
    await emitEvents([{ type: "account_config", id: "acc_chat" }])
    await page.waitForTimeout(600)
    await waitIdle()
    assert.equal(counts["/connections/integrations"], 1, "account_config must refresh /connections/integrations once")
    assert.equal(counts["/accounts?scope=mine"], 1, "account_config must refresh AccountsSummarySection once")
    assert.equal(counts["/github"] ?? 0, 0, "account_config must not refresh /github")

    // Config event: gh_config -> refreshes GitHubReposSection (/github) once without triggering integrations/accounts
    resetCounts()
    await emitEvents([{ type: "gh_config", id: "ghr_1" }])
    await page.waitForTimeout(600)
    await waitIdle()
    assert.equal(counts["/github"], 1, "gh_config must refresh GitHubReposSection (/github) once")
    assert.equal(counts["/connections/integrations"] ?? 0, 0, "gh_config must not refresh /connections/integrations")
    assert.equal(counts["/accounts?scope=mine"] ?? 0, 0, "gh_config must not refresh /accounts?scope=mine")

    // 2. Provider view (#/settings/connections/feishu): integrations + channelsApi.accounts() + Leftovers + CalendarSection
    await page.goto(`${base}/test/fixtures/connections-by-domain.html?sections#/settings/connections/feishu`)
    await page.locator('[data-provider-page="feishu"]').waitFor()
    await page.locator('[data-installation="con_29eaf"]').waitFor()
    await page.locator("[data-leftovers]").waitFor()
    await page.locator('[data-calendar-section="con_43a8"]').waitFor()
    await waitIdle()
    await page.waitForTimeout(100)
    resetCounts()

    for (let wave = 0; wave < 3; wave++) {
      await emitEvents(dataPlaneBurst)
      await page.waitForTimeout(450)
    }
    await page.waitForTimeout(700)
    await waitIdle()
    assert.deepEqual(counts, {}, `ProviderView must make 0 HTTP requests during data-plane sync, got ${JSON.stringify(counts)}`)

    // Config events on ProviderView: space_cleanup -> refreshes leftovers once; channel -> refreshes integrations + accounts once
    resetCounts()
    await emitEvents([{ type: "space_cleanup", id: "acc_leftover" }])
    await page.waitForTimeout(600)
    await waitIdle()
    assert.equal(counts["/channels/cleanup/leftovers"], 1, "space_cleanup must refresh leftovers once")
    assert.equal(counts["/personas"] ?? 0, 0, "space_cleanup must not refresh /personas")

    resetCounts()
    await emitEvents([{ type: "channel", id: "con_29eaf" }])
    await page.waitForTimeout(600)
    await waitIdle()
    assert.equal(counts["/connections/integrations"], 1, "channel must refresh integrations (x reused by channelsApi.accounts()) once")
    assert.equal(counts["/personas"], 1, "channel must refresh /personas once")
    assert.equal(counts["/channels"], 1, "channel must refresh /channels once")
    assert.equal(counts["/channels/cleanup/leftovers"] ?? 0, 0, "channel must not refresh leftovers")

    // Targeted steward event refreshes ONLY that connection's OwnerChip once
    resetCounts()
    await emitEvents([{ type: "steward", object_type: "connection", id: "con_29eaf" }])
    await page.waitForTimeout(600)
    await waitIdle()
    assert.deepEqual(counts, { "/stewards/connection/con_29eaf": 1 }, "steward event must refresh only the target connection's OwnerChip once")

    // Persona burst coalescing (6 events while first /personas stays held -> maxInFlight=1, 2 total requests)
    let markFirstPersonasStarted, releaseFirstPersonas
    const firstPersonasStarted = new Promise((r) => { markFirstPersonasStarted = r })
    const firstPersonasGate = new Promise((r) => { releaseFirstPersonas = r })
    personasGate = { markStarted: markFirstPersonasStarted, wait: firstPersonasGate }
    resetCounts()
    await emitEvents([{ type: "persona", id: "per_0" }])
    await firstPersonasStarted
    for (let i = 1; i < 6; i++) {
      await emitEvents([{ type: "persona", id: "per_" + i }])
    }
    await page.evaluate(() => new Promise((r) => setTimeout(r, 250)))
    releaseFirstPersonas()
    await waitForCount("/accounts/acc_chat", 2)
    await waitIdle()
    personasGate = null
    assert.equal(maxInFlight["/personas"], 1, `max /personas in-flight must be 1, got ${maxInFlight["/personas"]}`)
    assert.equal(counts["/personas"], 2, `6-event persona burst must coalesce cleanly to 2 requests, got ${counts["/personas"]}`)

    // 3. Connection detail views (#/settings/connections/connections/con_29eaf and con_43a8)
    resetCounts()
    await page.goto(`${base}/test/fixtures/connections-by-domain.html#/settings/connections/connections/con_29eaf`)
    await page.locator('[data-connection-detail="con_29eaf"]').waitFor()
    await page.locator('[data-channel-settings][data-spaces-loaded="true"]').waitFor()
    await waitIdle()
    assert.equal(counts["/spaces"], 2, "IM detail initial mount must fetch /spaces twice (accounts() + ChannelSettingsBlock)")
    resetCounts()

    for (let wave = 0; wave < 2; wave++) {
      await emitEvents(dataPlaneBurst)
      await page.waitForTimeout(450)
    }
    await page.waitForTimeout(700)
    await waitIdle()
    assert.deepEqual(counts, {}, `IM detail view must make 0 HTTP requests during data-plane sync, got ${JSON.stringify(counts)}`)

    resetCounts()
    await emitEvents([{ type: "channel", id: "con_29eaf" }])
    await page.waitForTimeout(600)
    await waitIdle()
    assert.equal(counts["/connections/integrations"], 1, "channel must refresh detail integrations (x reused by channelsApi.accounts()) once")
    assert.equal(counts["/personas"], 1, "channel must refresh detail /personas once")
    assert.equal(counts["/channels"], 1, "channel must refresh detail /channels once")
    assert.equal(counts["/spaces"], 1, "channel must refresh detail /spaces once without remounting ChannelSettingsBlock")

    await page.goto(`${base}/test/fixtures/connections-by-domain.html#/settings/connections/connections/con_43a8`)
    await page.locator('[data-connection-detail="con_43a8"]').waitFor()
    await page.locator('[data-calendar-section="con_43a8"]').waitFor()
    await page.locator('[data-owner-chip="connection:con_43a8"]').waitFor()
    await waitIdle()
    resetCounts()

    for (let wave = 0; wave < 2; wave++) {
      await emitEvents(dataPlaneBurst)
      await page.waitForTimeout(450)
    }
    await page.waitForTimeout(700)
    await waitIdle()
    assert.deepEqual(counts, {}, `Detail view must make 0 HTTP requests during data-plane sync, got ${JSON.stringify(counts)}`)

    // connection event refreshes detail & calendar section once
    resetCounts()
    await emitEvents([{ type: "connection", id: "con_43a8" }])
    await page.waitForTimeout(600)
    await waitIdle()
    assert.equal(counts["/connections/integrations"], 1, "connection must refresh /connections/integrations once")
    assert.equal(counts["/calendar/sources/con_43a8"], 1, "connection must refresh /calendar/sources once")

    assert.deepEqual(errors, [])
  } finally {
    await page.close()
  }
}

try {
  const only = process.env.STEVE_CONNECTIONS_CASE
  if (!only || only === "main") {
    await run({ width: 1440, scheme: "light", lang: "zh-CN" })
    await run({ width: 390, scheme: "dark", lang: "en" })
  }
  if (!only || only === "prod") {
    await runProdNoBotFeishu({ width: 1280, scheme: "light", lang: "zh-CN" })
    await runProdNoBotFeishu({ width: 390, scheme: "dark", lang: "en" })
  }
  if (!only || only === "sup4") {
    await runDataPlaneQuietAndConfigRefresh()
  }
  console.log("connections-by-domain ok")
} finally {
  await browser.close()
}
