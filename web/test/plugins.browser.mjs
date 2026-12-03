// Vite-only fixture: 设置 · 插件 (web/src/plugins.tsx) in the real SettingsView and Hub-managed provider
// plugin connection on #/integrations (web/src/integrations/index.tsx), every /api call answered here.
// Checks the 3-tab structure (已安装 / 商店 / 来源): attention notices first, installed plugins grouped by kind with
// health, companion daemon status/enablement, version detail sheet, rollback, explicit uninstall impact (with
// optional companion data purge), active connection links to #/integrations/connections/:id, NO connect button on
// the plugins page, expanded Store browsing with search/kind filters & release notes, Sources with private-library
// Bearer auth, theme registration and refusal, member permission gating, #/integrations companion prerequisite +
// optional-field-blank connect flow, and overflow-free layout at 1280 and 390 in light and dark mode.
import assert from "node:assert/strict"
import { mkdir } from "node:fs/promises"
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright")
const browser = await chromium.launch({ headless: true, ...(process.env.PLAYWRIGHT_EXECUTABLE ? { executablePath: process.env.PLAYWRIGHT_EXECUTABLE } : {}) })
const base = process.env.STEVE_TEST_WEB || "http://127.0.0.1:5197"
const shots = process.env.STEVE_TEST_SHOTS
if (shots) await mkdir(shots, { recursive: true })

const text = (en, zh) => ({ en, "zh-CN": zh })
const plugin = (p) => ({
  homepage: null,
  config: [],
  listed: true,
  unsupported: null,
  available: true,
  installed: null,
  update: false,
  connections: [],
  capabilities: [],
  versions: [],
  ...p,
})
const ocean = { id: "ocean", name: { en: "Ocean", "zh-CN": "海洋" }, kind: "accent", tokens: { light: { primary: "#0b6bc0" }, dark: { primary: "#4aa3f0" } } }

function view(owner) {
  return {
    target: "aarch64-apple-darwin",
    owner,
    stores: [
      {
        id: "infranite-steve-extensions",
        name: null,
        checked: null,
        official: true,
        private: false,
        plugins: [],
        ...(owner ? { address: "https://github.com/Infranite/steve-extensions", error: null } : { failed: false }),
      },
      {
        id: "local",
        name: text("Local plugins", "本地插件"),
        checked: Date.now() - 180_000,
        official: false,
        private: true,
        ...(owner ? { address: "/srv/steve-plugins", error: "no steve-store.json there" } : { failed: true }),
        plugins: [
          plugin({
            id: "example-im",
            name: "Example IM",
            summary: text("Chat as you", "以你的身份接入聊天"),
            kind: "provider",
            platform: "example",
            platform_name: text("Example Chat", "示例聊天"),
            identities: ["self"],
            capabilities: [
              { id: "im.read", risk: "read", label: text("Read conversations", "读取会话") },
              { id: "im.act_as_user", risk: "act_as_user", label: text("Send as you", "以你的身份发言") },
            ],
            has_companion: true,
            version: "0.2.0",
            latest: "0.2.0",
            homepage: "https://example.org/provider",
            update: true,
            config: [
              { key: "address", label: "Gateway", required: true, secret: false },
              { key: "token", label: "Token", required: true, secret: true },
            ],
            versions: [
              { version: "0.2.0", released_at: Date.now() - 86_400_000, protocol: 1, min_hub: "0.28.0", changelog: text("Improve reconnection", "优化断线重连"), compatible: true, available: true, has_companion: true },
              { version: "0.1.0", released_at: Date.now() - 7 * 86_400_000, protocol: 1, changelog: text("Initial release", "首个版本"), compatible: true, available: true, has_companion: true },
            ],
            installed: {
              version: "0.1.0",
              previous_version: "0.0.9",
              installed: 1,
              has_companion: true,
              config: [
                { key: "address", label: "Gateway", required: true, secret: false },
                { key: "token", label: "Token", required: true, secret: true },
              ],
              companion: {
                id: "example-gw",
                scope: "shared",
                configured: false,
                config: [{ key: "upstream_key", label: "Upstream key", required: true, secret: true }],
              },
            },
            connections: [
              { instance: "i1", connection: "c1", status: { state: "waiting", error: "dial tcp 127.0.0.1:443: connection refused" } },
            ],
          }),
          plugin({
            id: "calendar",
            name: "Team Calendar",
            summary: text("Calendar search and events", "搜索日历与事件"),
            kind: "provider",
            platform: "calendar",
            identities: ["self"],
            version: "1.0.0",
            installed: {
              version: "1.0.0",
              previous_version: null,
              installed: 1,
              has_companion: true,
              config: [{ key: "token", label: "Token", required: true, secret: true }],
              companion: { id: "cal-daemon", scope: "per_instance", configured: true, config: [] },
            },
          }),
          plugin({
            id: "ocean",
            name: text("Ocean", "海洋"),
            summary: text("A blue accent", "一种蓝色强调色"),
            kind: "theme",
            version: "1.0.0",
            installed: { version: "1.0.0", installed: 1, config: [] },
          }),
          plugin({
            id: "broken",
            name: "Broken",
            summary: "A theme with a bad token",
            kind: "theme",
            version: "1.0.0",
            installed: { version: "1.0.0", installed: 1, config: [] },
          }),
          plugin({
            id: "dusk",
            name: text("Dusk", "黄昏"),
            summary: text("A whole evening look", "一整套傍晚的外观"),
            kind: "theme",
            version: "0.3.0",
            versions: [{ version: "0.3.0", protocol: 1, changelog: text("Warmer palette", "更柔和的夜色"), compatible: true, available: true }],
          }),
          plugin({
            id: "later",
            name: "Later",
            summary: "From a newer Steve",
            kind: "tool",
            version: "1.0.0",
            unsupported: "kind",
            available: false,
          }),
        ],
      },
    ],
  }
}

const themes = {
  themes: [
    { store: "local", plugin: "ocean", version: "1.0.0", manifest: ocean },
    { store: "local", plugin: "broken", version: "1.0.0", manifest: { id: "broken", name: "Broken", kind: "accent", tokens: { light: { primary: "url(x)" } } } },
  ],
}

const errors = []
const open = async ({ width = 1440, theme = "light", owner = true } = {}) => {
  const page = await browser.newPage({ locale: "zh-CN", viewport: { width, height: 900 }, reducedMotion: "reduce", colorScheme: theme })
  page.on("pageerror", (e) => errors.push(e.message))
  const calls = []
  await page.addInitScript(() => localStorage.setItem("steve-lang", "zh-CN"))
  await page.route((u) => u.pathname.startsWith("/api/"), async (route) => {
    const r = route.request()
    const u = new URL(r.url())
    calls.push({
      method: r.method(),
      path: u.pathname,
      search: u.search,
      ...(r.method() === "POST" || r.method() === "PUT" ? { body: r.postDataJSON() } : {}),
    })
    const json = (body) => route.fulfill({ contentType: "application/json", body: JSON.stringify(body) })
    if (u.pathname === "/api/shell") return
    if (u.pathname === "/api/plugins") return json(view(owner))
    if (u.pathname === "/api/plugins/themes") return json(themes)
    if (u.pathname === "/api/vault/status") return json({ initialized: true, keychain: "ok", kek_version: 1, passkeys: 0, rotating: false })
    if (u.pathname === "/api/accounts") {
      return json([{ id: "a1", system: { id: "example", name: "Example", kind: "im" }, party: { id: "me", name: "Lee", type: "person", is_me: true }, kind: "user", handle: "lee", display_name: "Lee · Example", verified: true, confidence: 1, source: "", source_label: "", connection: { id: "c1" }, vault_items: [], revision: 1 }])
    }
    if (u.pathname === "/api/plugins/stores" && r.method() === "POST") return json({ id: "corp-private", private: true })
    if (u.pathname.endsWith("/refresh")) return json({ id: "infranite-steve-extensions", checked: Date.now(), error: null })
    if (r.method() === "PUT" && u.pathname.endsWith("/companion")) return json({ id: "example-gw", scope: "shared", configured: true, config: [], status: { state: "running", pid: 999 } })
    if (r.method() === "POST" && u.pathname.endsWith("/rollback")) return json({ version: "0.0.9", previous_version: "0.1.0", installed: Date.now() })
    if (r.method() === "POST" && u.pathname.startsWith("/api/plugins/installed/")) return json({ version: "0.3.0", installed: Date.now() })
    if (r.method() === "DELETE" && u.pathname.startsWith("/api/plugins/installed/")) return json({ ok: true })
    return route.fulfill({ status: 404, contentType: "application/json", body: JSON.stringify({ error: "fixture" }) })
  })
  await page.goto(base + `/test/fixtures/settings-panes.html${theme === "dark" ? "?theme=dark" : ""}#/settings/plugins`)
  await page.locator("[data-plugins]").waitFor()
  return { page, calls }
}

try {
  /* Owner: attention notices + 3 tabs (已安装 / 商店 / 来源) */
  {
    const { page, calls } = await open()
    assert.equal(await page.locator('[data-plugin-down="i1"]').count(), 1, "waiting connection is surfaced")
    assert.equal(await page.locator('[data-plugin-store-failed="local"]').count(), 1, "failed library is surfaced")
    assert.equal(await page.locator("[data-plugin-connect]").count(), 0, "no connect button on plugins page")

    /* Installed tab: grouped by kind, companion status, update strip with changelog, destination link */
    const im = page.locator('[data-plugins-installed] [data-plugin="example-im"]')
    assert.equal(await im.locator('[data-connection-state="waiting"]').count(), 1)
    assert.match(await im.locator("[data-connection-error]").innerText(), /connection refused/)
    assert.match(await im.locator("[data-plugin-update-row]").innerText(), /0\.2\.0/)
    assert.match(await im.locator("[data-plugin-update-row]").innerText(), /优化断线重连/)
    assert.equal(await im.locator('[data-plugin-companion="example-gw"][data-companion-state="unconfigured"]').count(), 1)
    assert.equal(
      await page.locator('[data-plugin-down="i1"] [data-plugin-down-link]').getAttribute("data-plugin-down-link"),
      "#/integrations/connections/c1",
      "down connection notice routes to #/integrations/connections/:id",
    )
    assert.equal(
      await im.locator("[data-plugin-connection-open]").getAttribute("data-plugin-connection-href"),
      "#/integrations/connections/c1",
      "active connection row routes to #/integrations/connections/:id",
    )

    const calendar = page.locator('[data-plugins-installed] [data-plugin="calendar"]')
    assert.equal(await calendar.locator('[data-plugin-destination="integrations"]').count(), 1)

    /* Owner configures shared companion daemon via PUT /companion */
    await im.locator("[data-plugin-companion-configure]").click()
    const compDlg = page.locator('[data-plugin-companion-dialog="example-gw"]')
    await compDlg.waitFor()
    const keyField = compDlg.locator('[data-companion-field="upstream_key"]')
    assert.equal(await keyField.getAttribute("type"), "password")
    await keyField.fill("fixture-secret")
    await compDlg.locator("[data-plugin-companion-save]").click()
    await compDlg.waitFor({ state: "detached" })
    assert.deepEqual(
      calls.find((c) => c.method === "PUT" && c.path === "/api/plugins/installed/local/example-im/companion"),
      { method: "PUT", path: "/api/plugins/installed/local/example-im/companion", search: "", body: { config: { upstream_key: "fixture-secret" } } },
    )

    /* Detail sheet: capabilities, read-only config preview, version history, rollback */
    await im.locator("[data-plugin-detail]").click()
    const sheet = page.locator('[data-plugin-detail-sheet="example-im"]')
    await sheet.waitFor()
    assert.equal(await sheet.locator("[data-plugin-detail-enable-companion]").count(), 1)
    assert.equal(await sheet.locator('[data-plugin-detail-connection="c1"]').count(), 1)
    assert.equal(await sheet.locator("[data-plugin-capabilities]").count(), 1)
    assert.equal(await sheet.locator("[data-plugin-config-preview]").count(), 1)
    assert.equal(await sheet.locator('[data-plugin-version-row="0.2.0"]').count(), 1)
    await sheet.locator("[data-plugin-rollback]").click()
    await page.waitForSelector('[data-plugin-detail-sheet="example-im"] [data-plugin-rollback]:not([disabled])')
    assert.ok(calls.some((c) => c.method === "POST" && c.path === "/api/plugins/installed/local/example-im/rollback"))

    /* Uninstall dialog on connected plugin: blocked by active connection */
    await sheet.locator("[data-plugin-detail-uninstall]").click()
    const blockedDlg = page.locator('[data-plugin-uninstall-dialog="example-im"]')
    await blockedDlg.waitFor()
    assert.equal(await blockedDlg.locator("[data-plugin-uninstall-blocked]").count(), 1)
    assert.equal(await blockedDlg.locator("[data-plugin-uninstall-confirm]").isDisabled(), true)
    await blockedDlg.locator('[data-slot="alert-dialog-cancel"]').click()
    await blockedDlg.waitFor({ state: "detached" })
    await sheet.locator('[data-slot="sheet-close"]').click()
    await sheet.waitFor({ state: "detached" })

    /* Uninstall dialog on unconnected companion plugin: explicit impact & purge_data checkbox */
    await calendar.locator("[data-plugin-more]").click()
    await page.locator("[data-plugin-uninstall]").click()
    const unDlg = page.locator('[data-plugin-uninstall-dialog="calendar"]')
    await unDlg.waitFor()
    assert.equal(await unDlg.locator("[data-plugin-uninstall-impact]").count(), 1)
    await unDlg.locator("[data-plugin-uninstall-purge]").check()
    await unDlg.locator("[data-plugin-uninstall-confirm]").click()
    await unDlg.waitFor({ state: "detached" })
    assert.ok(
      calls.some((c) => c.method === "DELETE" && c.path === "/api/plugins/installed/local/calendar" && c.search === "?purge_data=true"),
      "purge_data=true is forwarded on uninstall",
    )

    /* Themes registered/refused on open */
    await page.locator('[data-plugin="ocean"] [data-plugin-theme="ocean"]').waitFor()
    assert.match(await page.locator('[data-plugin="broken"] [data-plugin-theme="refused"]').innerText(), /primary/)

    /* Store tab: official store expanded by default, unread notice, search/filter, install & refresh themes */
    await page.locator('[data-plugins-tab="store"]').click()
    const store = page.locator("[data-plugins-store]")
    await store.waitFor()
    assert.equal(await store.locator('[data-store-catalog="infranite-steve-extensions"][data-store-expanded="true"]').count(), 1)
    assert.equal(await store.locator('[data-plugin="dusk"] [data-plugin-install]').count(), 1)
    assert.equal(await store.locator('[data-plugin="later"] [data-plugin-install]').count(), 0)
    assert.equal(await store.locator('[data-plugin="later"] [data-plugin-why="unsupported"]').count(), 1)

    assert.equal(calls.filter((c) => c.path.endsWith("/refresh")).length, 0)
    await store.locator('[data-store-unread-notice="infranite-steve-extensions"] [data-store-read]').click()
    await page.waitForTimeout(100)
    assert.deepEqual(
      calls.filter((c) => c.path.endsWith("/refresh")).map((c) => c.path),
      ["/api/plugins/stores/infranite-steve-extensions/refresh"],
    )

    const beforeThemes = calls.filter((c) => c.path === "/api/plugins/themes").length
    await store.locator('[data-plugin="dusk"] [data-plugin-install]').click()
    await page.waitForTimeout(200)
    assert.ok(calls.some((c) => c.method === "POST" && c.path === "/api/plugins/installed/local/dusk"))
    assert.ok(calls.filter((c) => c.path === "/api/plugins/themes").length > beforeThemes, "themes reload after install")

    /* Sources tab: private badge, in-use store remove disabled, add private library with Bearer token */
    await page.locator('[data-plugins-tab="sources"]').click()
    const sources = page.locator("[data-plugins-sources]")
    await sources.waitFor()
    assert.equal(await sources.locator('[data-plugin-store="local"] [data-store-private-badge]').count(), 1)
    assert.equal(await sources.locator('[data-plugin-store="local"] [data-store-remove]').isDisabled(), true)
    await sources.locator("[data-plugin-add-address]").fill("https://plugins.example.org/steve-store.json")
    await sources.locator("[data-plugin-add-auth-toggle]").click()
    await sources.locator("[data-plugin-add-token]").fill("secret-bearer-token")
    await sources.locator("[data-plugin-add-go]").click()
    await page.waitForFunction(() => document.querySelector("[data-plugin-add-address]")?.value === "")
    assert.deepEqual(
      calls.find((c) => c.method === "POST" && c.path === "/api/plugins/stores"),
      {
        method: "POST",
        path: "/api/plugins/stores",
        search: "",
        body: { address: "https://plugins.example.org/steve-store.json", auth_token: "secret-bearer-token" },
      },
    )

    /* Registered theme is a choice in 外观 */
    await page.locator('[data-plugins-tab="installed"]').click()
    await page.locator('[data-plugin="ocean"] [data-plugin-theme-open]').click()
    await page.locator('[data-appearance="accent"] [data-choice="ocean"]').waitFor()
    await page.locator('[data-appearance="accent"] [data-choice="ocean"]').click()
    assert.equal(await page.evaluate(() => getComputedStyle(document.documentElement).getPropertyValue("--primary").trim()), "#0b6bc0")
    assert.equal(await page.locator('[data-appearance="accent"] [data-choice="broken"]').count(), 0, "a refused theme is never a choice")
    assert.equal(await page.locator("[data-appearance-plugins]").getAttribute("href"), "#/settings/plugins")
    await page.close()
  }

  /* Member: no owner controls, no store addresses, no connect buttons */
  {
    const { page } = await open({ owner: false })
    assert.equal(
      await page.locator("[data-plugin-install], [data-plugin-more], [data-plugin-companion-configure], [data-plugin-connect]").count(),
      0,
    )
    assert.equal(await page.locator('[data-plugin="calendar"] [data-plugin-destination="integrations"]').count(), 1)
    await page.locator('[data-plugins-tab="sources"]').click()
    assert.equal(await page.locator("[data-plugin-add], [data-store-refresh], [data-store-remove], [data-store-address]").count(), 0)
    await page.close()
  }

  /* #/integrations: Hub-managed provider plugin shared-companion prerequisite + optional-blank connect */
  const openIntegrations = async ({ width = 1280, theme = "light", owner = true, initialConfigured = false } = {}) => {
    let companionConfigured = initialConfigured
    let connected = false
    const calls = []
    const page = await browser.newPage({
      locale: "zh-CN",
      viewport: { width, height: 800 },
      reducedMotion: "reduce",
      colorScheme: theme,
    })
    page.on("pageerror", (e) => errors.push(e.message))
    await page.addInitScript(() => localStorage.setItem("steve-lang", "zh-CN"))

    const pluginsPayload = () => ({
      target: "aarch64-apple-darwin",
      owner,
      stores: [
        {
          id: "private-lib",
          name: text("Private Library", "私有插件库"),
          checked: Date.now() - 60_000,
          official: false,
          private: true,
          plugins: [
            plugin({
              id: "bridge-im",
              name: text("Bridge IM", "桥接消息"),
              summary: text("Managed messaging bridge", "由 Hub 托管的消息接入插件"),
              kind: "provider",
              platform: "example",
              platform_name: text("Example Chat", "示例聊天"),
              identities: ["self", "bot"],
              has_companion: true,
              version: "0.4.0",
              installed: {
                version: "0.4.0",
                installed: 1,
                has_companion: true,
                config: [
                  { key: "gateway_url", label: text("Gateway URL", "网关地址"), required: false, secret: false },
                  { key: "gateway_token", label: text("Gateway token", "网关令牌"), required: false, secret: true },
                ],
                companion: {
                  id: "bridge-gateway",
                  scope: "shared",
                  configured: companionConfigured,
                  config: [],
                  ...(companionConfigured
                    ? { endpoint: "http://127.0.0.1:18440", status: { state: "running", pid: 4321 } }
                    : {}),
                },
              },
              connections: connected
                ? [{ instance: "inst_1", connection: "con_plugin_1", status: { state: "running" } }]
                : [],
            }),
          ],
        },
      ],
    })

    const integrationsPayload = () => ({
      areas: [{ id: "channel", label: "渠道" }],
      domains: [
        { id: "im", label: "消息（IM）", areas: ["channel", "send_as_you"] },
        { id: "mail", label: "邮件", areas: ["mail"] },
      ],
      callback_urls: [],
      providers: [
        {
          id: "mail",
          name: "邮箱",
          status: "supported",
          adapters: [
            { id: "imap", name: "IMAP", identity: "account", auth: "credential", device: false, capabilities: [], pairing: null, channel: null },
          ],
          areas: [{ area: "mail", state: "supported" }],
          connections: [],
        },
        ...(connected
          ? [
              {
                id: "example",
                name: "示例聊天",
                status: "supported",
                adapters: [],
                areas: [{ area: "channel", state: "supported" }],
                connections: [
                  {
                    id: "con_plugin_1",
                    account_id: "acc_plugin_1",
                    adapter: "ext_ws",
                    adapter_name: "External channel",
                    provider: "example",
                    provider_name: "示例聊天",
                    plugin_id: "bridge-im",
                    identity: "self",
                    name: "示例账号",
                    handle: "example:u_1",
                    status: "ok",
                    installed: true,
                    health: { last_ok: Date.now() - 5_000, last_error: "", error_at: 0 },
                    last_sync: Date.now() - 5_000,
                    caps: ["msg.receive"],
                    available_caps: ["msg.receive"],
                    capabilities: [{ area: "channel", state: "on", missing_scopes: [], suggested_scopes: [], caps: ["msg.receive"] }],
                    linked: [{ domain: "im", count: 2, href: "#/channels/acc/con_plugin_1" }],
                  },
                ],
              },
            ]
          : []),
      ],
      installations: [],
    })

    await page.route((u) => u.pathname.startsWith("/api/"), async (route) => {
      const r = route.request()
      const u = new URL(r.url())
      calls.push({
        method: r.method(),
        path: u.pathname,
        ...(r.method() === "POST" || r.method() === "PUT" ? { body: r.postDataJSON() } : {}),
      })
      const json = (body, status = 200) =>
        route.fulfill({ status, contentType: "application/json", body: JSON.stringify(body) })
      if (u.pathname === "/api/connections/integrations") return json(integrationsPayload())
      if (u.pathname === "/api/plugins") return json(pluginsPayload())
      if (u.pathname === "/api/vault/status") {
        return json({ initialized: true, keychain: "ok", kek_version: 1, passkeys: 0, rotating: false })
      }
      if (r.method() === "PUT" && u.pathname === "/api/plugins/installed/private-lib/bridge-im/companion") {
        companionConfigured = true
        return json({
          id: "bridge-gateway",
          scope: "shared",
          configured: true,
          config: [],
          endpoint: "http://127.0.0.1:18440",
          status: { state: "running", pid: 4321 },
        })
      }
      if (r.method() === "POST" && u.pathname === "/api/plugins/installed/private-lib/bridge-im/connect") {
        if (!companionConfigured) {
          return json({ error: "companion_not_configured" }, 400)
        }
        connected = true
        return json({ instance: "inst_1", connection: "con_plugin_1" })
      }
      if (u.pathname === "/api/channels") return json({ accounts: [] })
      if (u.pathname === "/api/connections") return json([])
      if (u.pathname === "/api/spaces" || u.pathname === "/api/personas") return json([])
      if (u.pathname === "/api/me/contact") return json({ id: "p_me", name: "示例用户", is_me: true, avatar: null })
      if (u.pathname.startsWith("/api/stewards/")) {
        return json({
          object: { object_type: "connection", object_id: "con_plugin_1", type_label: "Connection", name: "示例账号" },
          stewards: [],
        })
      }
      return json({ error: "fixture" }, 404)
    })

    const q = theme === "dark" ? "?dark" : ""
    await page.goto(`${base}/test/fixtures/connections-by-domain.html${q}#/integrations`)
    await page.locator("[data-integrations-plugins]").waitFor()
    return { page, calls }
  }

  /* Non-owner blocked cleanly when shared companion is not enabled yet */
  {
    const { page, calls } = await openIntegrations({ owner: false, initialConfigured: false })
    assert.equal(await page.locator('[data-plugin-needs-companion="bridge-im"]').count(), 1)
    assert.equal(await page.locator('[data-integrations-plugin-companion="bridge-im"]').count(), 0)
    await page.locator('[data-integrations-plugin-connect="bridge-im"]').click()
    await page.locator('[data-plugin-connect-dialog="companion-required"]').waitFor()
    assert.equal(await page.locator("[data-plugin-connect-enable-companion]").count(), 0)
    assert.equal(calls.filter((c) => c.path.endsWith("/connect")).length, 0, "must never fire connect before companion is enabled")
    await page.close()
  }

  /* Owner enables zero-field shared companion from #/integrations, then connects with optional fields left blank */
  {
    const { page, calls } = await openIntegrations({ owner: true, initialConfigured: false })
    assert.equal(
      calls.filter((c) => c.method === "GET" && c.path === "/api/plugins").length,
      1,
      "overview must fetch /api/plugins once",
    )
    assert.equal(await page.locator('[data-integrations-plugin-companion="bridge-im"]').count(), 1)
    await page.locator('[data-integrations-plugin-connect="bridge-im"]').click()
    await page.locator('[data-plugin-connect-dialog="companion-required"]').waitFor()
    assert.equal(calls.filter((c) => c.path.endsWith("/connect")).length, 0)

    /* Transition smoothly into zero-field CompanionConfigDialog */
    await page.locator("[data-plugin-connect-enable-companion]").click()
    const compDlg = page.locator('[data-plugin-companion-dialog="bridge-gateway"]')
    await compDlg.waitFor()
    assert.equal(await compDlg.locator("[data-companion-no-fields]").count(), 1)
    await compDlg.locator("[data-plugin-companion-save]").click()
    await compDlg.waitFor({ state: "detached" })
    assert.deepEqual(
      calls.find((c) => c.method === "PUT" && c.path === "/api/plugins/installed/private-lib/bridge-im/companion"),
      { method: "PUT", path: "/api/plugins/installed/private-lib/bridge-im/companion", body: { config: {} } },
    )

    /* Connect dialog opens automatically with optional fields blank and submit enabled */
    const connDlg = page.locator('[data-plugin-connect-dialog="bridge-im"]')
    await connDlg.waitFor()
    assert.equal(await connDlg.locator("[data-plugin-connect-companion-ready]").count(), 1)
    assert.equal(await connDlg.locator("[data-plugin-optional-hint]").count(), 1)
    assert.equal(await connDlg.locator('[data-plugin-field="gateway_url"]').inputValue(), "")
    assert.equal(await connDlg.locator('[data-plugin-field="gateway_token"]').inputValue(), "")
    assert.equal(await connDlg.locator("[data-plugin-connect-submit]").isDisabled(), false)

    /* Leave optional gateway_url / gateway_token blank and submit */
    await connDlg.locator("[data-plugin-connect-submit]").click()
    await page.locator('[data-connection-detail="con_plugin_1"]').waitFor()
    await page.locator("[data-conn-owner]").waitFor()
    assert.deepEqual(
      calls.find((c) => c.method === "POST" && c.path === "/api/plugins/installed/private-lib/bridge-im/connect"),
      {
        method: "POST",
        path: "/api/plugins/installed/private-lib/bridge-im/connect",
        body: { config: {}, identity: "self" },
      },
    )
    assert.equal(
      calls.filter((c) => c.method === "GET" && c.path === "/api/plugins").length,
      3,
      "only initial load, companion reload, and connect reload should fetch /api/plugins (not detail route)",
    )

    /* Platform-specific provider route surfaces installed plugin for that platform */
    await page.goto(`${base}/test/fixtures/connections-by-domain.html#/integrations/example`)
    await page.locator('[data-provider-page="example"] [data-provider-plugins]').waitFor()
    assert.equal(await page.locator('[data-provider-plugins] [data-integrations-plugin="bridge-im"]').count(), 1)
    await page.close()
  }

  /* Responsive overflow check in light and dark mode (1280 & 390) */
  for (const theme of ["light", "dark"]) {
    for (const width of [1280, 390]) {
      const { page } = await open({ width, theme })
      await page.locator('[data-plugin="ocean"] [data-plugin-theme="ocean"]').waitFor()
      const over = await page.evaluate(() => document.documentElement.scrollWidth - window.innerWidth)
      assert.ok(over <= 0, `plugins ${theme} ${width}: ${over}px wider than the screen`)
      if (shots) await page.screenshot({ path: `${shots}/plugins-${theme}-${width}.png`, fullPage: true })
      await page.close()

      const { page: intPage } = await openIntegrations({ width, theme, owner: true, initialConfigured: false })
      const intOver = await intPage.evaluate(() => document.documentElement.scrollWidth - window.innerWidth)
      assert.ok(intOver <= 0, `integrations-plugins ${theme} ${width}: ${intOver}px wider than the screen`)
      await intPage.close()
    }
  }
  assert.deepEqual(errors, [])
  console.log("plugins browser: ok")
} finally {
  await browser.close()
}
