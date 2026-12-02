// 飞书 托管 without a bot (Hub §16): a channel service that names its platform projects under the IM
// capability domain as its own Feishu / Lark connection without a bot or native Feishu app console.
// Also covers the adapter-not-installed (`installed: false`) attention state on both the Connections
// overview and the provider view at 1280 and 390 px.
import assert from "node:assert/strict"
import { mkdirSync } from "node:fs"
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright")
const browser = await chromium.launch({ headless: true, ...(process.env.PLAYWRIGHT_EXECUTABLE ? { executablePath: process.env.PLAYWRIGHT_EXECUTABLE } : {}) })
const base = process.env.STEVE_TEST_WEB || "http://127.0.0.1:5199"
const shots = process.env.STEVE_TEST_SHOTS; if (shots) mkdirSync(shots, { recursive: true })

const now = Date.now(), m = 60_000
const health = () => ({ last_ok: now - m, last_error: "", error_at: 0 })
const cap = (area, state) => ({ area, state, missing_scopes: [], suggested_scopes: [], caps: state === "on" ? ["msg.receive"] : [] })
const feishuAdapters = [
  { id: "feishu_app", name: "机器人", identity: "bot", auth: "credential", device: false, capabilities: [{ area: "channel", caps: ["msg.receive"], scopes: [], planned: false }] },
  { id: "feishu_user", name: "你本人", identity: "self", auth: "oauth", device: true, pairing: { with: ["feishu_app"], required: true }, capabilities: [{ area: "channel", caps: ["msg.receive"], scopes: [], planned: false }] },
]
// Healthy service-hosted Feishu proxy (adapter ext_ws, listed under feishu because its service said so).
const proxy = {
  id: "conn_proxy",
  account_id: "acc_proxy",
  adapter: "ext_ws",
  adapter_name: "其他聊天工具",
  provider: "feishu",
  provider_name: "飞书 / Lark",
  plugin_id: "openlark",
  identity: "self",
  name: "李雷",
  handle: "acme:id:7001",
  status: "ok",
  installed: true,
  health: health(),
  last_sync: now,
  capabilities: [cap("channel", "on"), cap("send_as_you", "off")],
  linked: [{ domain: "im", count: 3, href: "#/channels/acc/conn_proxy" }],
}
// A second connection whose adapter/plugin is not currently installed on the Hub.
const missingAdapterProxy = {
  id: "conn_proxy_missing",
  account_id: "acc_proxy_missing",
  adapter: "ext_ws",
  adapter_name: "其他聊天工具",
  provider: "feishu",
  provider_name: "飞书 / Lark",
  plugin_id: "legacy-lark",
  identity: "self",
  name: "韩梅梅",
  handle: "acme:id:7002",
  status: "ok",
  installed: false,
  health: health(),
  last_sync: now - 10 * m,
  capabilities: [cap("channel", "on")],
  linked: [],
}
const integrations = {
  areas: [{ id: "channel", label: "聊天" }, { id: "send_as_you", label: "以你身份发送" }],
  domains: [{ id: "im", label: "消息（IM）", areas: ["channel", "send_as_you"] }],
  providers: [
    { id: "feishu", name: "飞书 / Lark", status: "supported", areas: [{ area: "channel", state: "supported" }], adapters: feishuAdapters, connections: [proxy, missingAdapterProxy] },
    { id: "ext_ws", name: "其他聊天工具", status: "supported", areas: [{ area: "channel", state: "supported" }], adapters: [{ id: "ext_ws", name: "其他聊天工具", identity: "self", auth: "credential", device: false, capabilities: [] }], connections: [] },
  ],
  installations: [
    { id: "conn_proxy", provider: "feishu", provider_name: "飞书 / Lark", name: "李雷", status: "ok", missing: 0, identities: [{ kind: "you", connection: proxy }] },
    { id: "conn_proxy_missing", provider: "feishu", provider_name: "飞书 / Lark", name: "韩梅梅", status: "ok", missing: 0, identities: [{ kind: "you", connection: missingAdapterProxy }] },
  ],
  callback_urls: [],
}

const run = async ({ width }) => {
  const page = await browser.newPage({ locale: "zh-CN", viewport: { width, height: 900 }, reducedMotion: "reduce" })
  page.setDefaultTimeout(10000)
  const errors = []; page.on("pageerror", (e) => errors.push(e.message))
  await page.addInitScript(() => localStorage.setItem("steve-lang", "zh-CN"))
  await page.route("**/*", async (route) => {
    const u = new URL(route.request().url()); if (u.origin !== base) return route.abort(); if (!u.pathname.startsWith("/api/")) return route.continue()
    const p = u.pathname.slice(4)
    let data
    if (p === "/connections/integrations") data = integrations
    else if (p === "/channels") data = { accounts: [] }
    else if (p === "/connections" || p === "/spaces" || p === "/personas" || p === "/channels/cleanup/leftovers") data = []
    else if (p === "/vault/status") data = { initialized: true }
    else if (p.endsWith("/registrations/current")) data = null
    else return route.fulfill({ status: 404, contentType: "application/json", body: JSON.stringify({ error: "fixture" }) })
    return route.fulfill({ status: 200, contentType: "application/json", body: JSON.stringify(data) })
  })
  try {
    // Connections overview (by capability domain): healthy proxy sits quietly under IM with no status
    // badge and no ghost ext_ws card; uninstalled adapter surfaces `not_installed` in both notice and row.
    await page.goto(base + "/test/fixtures/comm-pages.html?view=integrations")
    await page.locator('[data-domain-section="im"] [data-connection-row="conn_proxy"]').waitFor()
    const okRow = page.locator('[data-domain-section="im"] [data-connection-row="conn_proxy"]')
    assert.match(await okRow.innerText(), /李雷/)
    assert.match(await okRow.innerText(), /飞书 \/ Lark/)
    assert.doesNotMatch(await okRow.innerText(), /机器人/)
    assert.equal(await okRow.locator("[data-conn-attention]").count(), 0, "healthy connection renders no status badge")
    assert.equal(await page.getByText("其他聊天工具").count(), 0, "generic ext_ws ghost card is never shown")

    const missingRow = page.locator('[data-domain-section="im"] [data-connection-row="conn_proxy_missing"]')
    assert.equal(await missingRow.locator('[data-conn-attention="not_installed"]').count(), 1)
    assert.match(await missingRow.locator('[data-conn-attention="not_installed"]').innerText(), /适配器未安装/)
    assert.equal(await page.locator('[data-integrations-attention] [data-attention-connection="conn_proxy_missing"]').count(), 1)
    assert.equal(await page.locator('[data-integrations-attention] [data-attention-connection="conn_proxy"]').count(), 0)
    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true, `overview overflow at ${width}px`)

    // Provider page: service-hosted installation has no bot section or native Feishu app console,
    // and uninstalled adapter shows the not-installed blocked note.
    await page.goto(base + "/test/fixtures/comm-pages.html?view=provider&id=feishu")
    await page.locator('[data-installation="conn_proxy"]').waitFor()
    const card = page.locator('[data-installation="conn_proxy"]')
    assert.equal(await card.locator('[data-identity="you"]').count(), 1)
    assert.equal(await card.locator('[data-identity="steve"]').count(), 0, "no bot section in a service's installation")
    assert.equal(await card.locator("[data-who-works]").count(), 0)
    assert.equal(await card.getByText("开发者后台").count(), 0)

    const missingCard = page.locator('[data-installation="conn_proxy_missing"]')
    assert.equal(await missingCard.locator('[data-blocked="not_installed"]').count(), 1)
    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true, `provider overflow at ${width}px`)
    if (shots) await page.screenshot({ path: `${shots}/feishu-proxy-${width}.png`, fullPage: true })
    assert.deepEqual(errors, [])
  } catch (e) { console.error(await page.locator("body").innerText(), errors); throw e } finally { await page.close() }
}
try { for (const width of [1280, 390]) await run({ width }) } finally { await browser.close() }
console.log(JSON.stringify({ passed: true, scenarios: ["proxy under IM domain", "not_installed attention & row badge", "no ghost ext_ws", "no bot section or Feishu console", "1280 and 390 px"] }))
