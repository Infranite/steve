// Vite-only fixture: 设置 · 插件 (web/src/plugins.tsx) in the real SettingsView, every /api call answered here.
// Checks the 3-tab structure (已安装 / 商店 / 来源): attention notices first, installed plugins grouped by kind with
// health, companion daemon status/configuration, version detail sheet, rollback, explicit uninstall impact (with
// optional companion data purge), NO connect button on the plugins page (routes to #/integrations instead), expanded
// Store browsing with search/kind filters & release notes, Sources with private-library Bearer auth, theme registration
// and refusal, member permission gating, and overflow-free layout at 1440 and 390 in light and dark mode.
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
            domains: ["im"],
            linked_totals: [
              { domain: "im", count: 12, href: "#/channels/acc/c1" },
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
              private_data_bytes: 254_000,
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
              {
                instance: "i1",
                connection: "c1",
                account_name: "张明",
                status: { state: "waiting", error: "dial tcp 127.0.0.1:443: connection refused" },
                linked: [{ domain: "im", count: 12, href: "#/channels/acc/c1" }],
              },
            ],
          }),
          plugin({
            id: "calendar",
            name: "Team Calendar",
            summary: text("Calendar search and events", "搜索日历与事件"),
            kind: "provider",
            platform: "calendar",
            capabilities: [
              { id: "calendar.read", risk: "read", label: text("Read calendars", "同步日历") },
            ],
            domains: ["calendar"],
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

    /* Installed tab: grouped by kind by default, capability pills & linked summary on cards, healthy cards show NO health badge */
    const im = page.locator('[data-plugins-installed] [data-plugin="example-im"]')
    assert.equal(await im.locator('[data-plugin-health="waiting"]').count(), 1, "abnormal plugin surfaces health badge")
    assert.equal(await im.locator('[data-plugin-card-capabilities] [data-plugin-cap="im.read"]').count(), 1)
    assert.equal(await im.locator('[data-plugin-card-linked] [data-plugin-linked-item="im"]').count(), 1)
    assert.match(await im.locator("[data-plugin-conn-count]").innerText(), /1 条连接/)
    assert.match(await im.locator("[data-plugin-private-data]").innerText(), /248 KB/)
    assert.equal(await im.locator('[data-connection-state="waiting"]').count(), 1)
    assert.match(await im.locator("[data-connection-error]").innerText(), /connection refused/)
    assert.match(await im.locator("[data-plugin-update-row]").innerText(), /0\.2\.0/)
    assert.match(await im.locator("[data-plugin-update-row]").innerText(), /优化断线重连/)
    assert.equal(await im.locator('[data-plugin-companion="example-gw"][data-companion-state="unconfigured"]').count(), 1)

    const calendar = page.locator('[data-plugins-installed] [data-plugin="calendar"]')
    assert.equal(await calendar.locator("[data-plugin-health]").count(), 0, "healthy idle plugin renders no status badge")
    assert.equal(await calendar.locator('[data-plugin-card-capabilities] [data-plugin-cap="calendar.read"]').count(), 1)
    assert.equal(await calendar.locator('[data-plugin-destination="integrations"]').count(), 1)

    /* Installed capability chip filter & By-domain grouping toggle */
    await page.locator('[data-installed-facet="calendar"]').click()
    assert.equal(await page.locator('[data-plugins-installed] [data-plugin="calendar"]').count(), 1)
    assert.equal(await page.locator('[data-plugins-installed] [data-plugin="example-im"]').count(), 0)
    await page.locator('[data-installed-facet="all"]').click()
    await page.locator('[data-groupby-opt="domain"]').click()
    assert.equal(await page.locator('[data-plugins-domain-group="im"] [data-plugin="example-im"]').count(), 1)
    assert.equal(await page.locator('[data-plugins-domain-group="calendar"] [data-plugin="calendar"]').count(), 1)
    await page.locator('[data-groupby-opt="kind"]').click()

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

    /* Detail sheet: capabilities, linked data, read-only config preview, version history, rollback */
    await im.locator("[data-plugin-detail]").click()
    const sheet = page.locator('[data-plugin-detail-sheet="example-im"]')
    await sheet.waitFor()
    assert.equal(await sheet.locator("[data-plugin-capabilities]").count(), 1)
    assert.equal(await sheet.locator('[data-plugin-detail-linked] [data-plugin-detail-linked-item="im"]').count(), 1)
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

    /* Store tab: official store expanded by default, capability domain chips, unread notice, search/filter, install & refresh themes */
    await page.locator('[data-plugins-tab="store"]').click()
    const store = page.locator("[data-plugins-store]")
    await store.waitFor()
    assert.equal(await store.locator('[data-store-catalog="infranite-steve-extensions"][data-store-expanded="true"]').count(), 1)
    assert.equal(await store.locator('[data-store-domain="im"]').count(), 1)
    await store.locator('[data-store-domain="calendar"]').click()
    assert.equal(await store.locator('[data-plugin="calendar"]').count(), 1)
    assert.equal(await store.locator('[data-plugin="example-im"]').count(), 0)
    await store.locator('[data-store-domain="all"]').click()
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

  /* Responsive overflow check in light and dark mode */
  for (const theme of ["light", "dark"]) {
    for (const width of [1440, 390]) {
      const { page } = await open({ width, theme })
      await page.locator('[data-plugin="ocean"] [data-plugin-theme="ocean"]').waitFor()
      const over = await page.evaluate(() => document.documentElement.scrollWidth - window.innerWidth)
      assert.ok(over <= 0, `${theme} ${width}: ${over}px wider than the screen`)
      if (shots) await page.screenshot({ path: `${shots}/plugins-${theme}-${width}.png`, fullPage: true })
      await page.close()
    }
  }
  assert.deepEqual(errors, [])
  console.log("plugins browser: ok")
} finally {
  await browser.close()
}
