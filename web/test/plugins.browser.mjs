// Vite-only fixture: 设置 · 插件 (web/src/plugins.tsx) in the real SettingsView and Hub-managed provider
// plugin connection on #/settings/connections (web/src/integrations/index.tsx), every /api call answered here.
// Checks the 3-tab structure (已安装 / 商店 / 来源): attention notices first, installed plugins grouped by kind with
// health, companion daemon status/enablement, version detail sheet, rollback, explicit uninstall impact (with
// optional companion data purge), active connection links to #/settings/connections/connections/:id, NO connect button on
// the plugins page, expanded Store browsing with search/kind filters & release notes, Sources with private-library
// Bearer auth, theme registration and refusal, member permission gating, #/settings/connections companion prerequisite +
// optional-field-blank connect flow, and overflow-free layout at 1280 and 390 in light and dark mode.
import assert from "node:assert/strict"
import { mkdir } from "node:fs/promises"
import { compareSemver } from "../src/plugins-model.ts"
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

function view(owner, state = {}) {
  const imVersion = state.imVersion ?? "0.1.0"
  const imPrevious = state.imPrevious ?? "0.0.9"
  const imCompanionConfigured = state.imCompanionConfigured ?? false
  const sharedSyncInstalled = state.sharedSyncInstalled ?? true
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
            platform: "feishu",
            platform_name: text("Feishu / Lark", "飞书 / Lark"),
            identities: ["self"],
            capabilities: [
              { id: "im.read", risk: "read", label: text("Read conversations", "读取会话") },
              { id: "im.act_as_user", risk: "act_as_user", label: text("Send as you", "以你的身份发言") },
            ],
            has_companion: true,
            version: "0.2.0",
            latest: "0.3.0-incompatible",
            homepage: "https://example.org/provider",
            update: imVersion !== "0.2.0",
            config: [
              { key: "address", label: "Gateway", required: true, secret: false },
              { key: "token", label: "Token", required: true, secret: true },
            ],
            versions: [
              { version: "0.3.0-incompatible", released_at: Date.now() - 43_200_000, protocol: 2, min_hub: "0.99.0", changelog: text("Future hub only", "需要更新版 Hub"), compatible: false, unsupported: "min_hub", available: true, has_companion: true },
              { version: "0.2.0", released_at: Date.now() - 86_400_000, protocol: 2, min_hub: "0.28.0", changelog: text("### Highlights\n\n- **Improve reconnection:** heartbeat via `channel.v2`", "### 更新要点\n\n- **优化断线重连：** 改进心跳恢复（`channel.v2`）"), compatible: true, unsupported: null, available: true, has_companion: true },
              { version: "0.1.0", released_at: Date.now() - 7 * 86_400_000, protocol: 2, changelog: text("Initial release", "首个版本"), compatible: true, unsupported: null, available: true, has_companion: true },
              { version: "0.0.9", released_at: Date.now() - 14 * 86_400_000, protocol: 1, changelog: text("Early build", "早期版本"), compatible: false, unsupported: "protocol_retired", available: false, has_companion: true },
            ],
            installed: {
              version: imVersion,
              previous_version: imPrevious,
              installed: 1,
              has_companion: true,
              config: [
                { key: "address", label: "Gateway", required: true, secret: false },
                { key: "token", label: "Token", required: true, secret: true },
              ],
              companion: {
                id: "example-gw",
                scope: "shared",
                configured: imCompanionConfigured,
                config: [{ key: "upstream_key", label: "Upstream key", required: true, secret: true }],
                ...(imCompanionConfigured ? { status: { state: "running", pid: 999 } } : {}),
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
            id: "shared-sync",
            name: "Shared Sync",
            summary: text("Shared daemon without connections", "无活跃连接的共享伴生插件"),
            kind: "driver",
            has_companion: true,
            version: "1.0.0",
            installed: sharedSyncInstalled
              ? {
                  version: "1.0.0",
                  previous_version: null,
                  installed: 1,
                  has_companion: true,
                  config: [],
                  companion: { id: "shared-sync-gw", scope: "shared", configured: true, config: [], status: { state: "running", pid: 777 } },
                }
              : null,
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
const open = async ({ width = 1440, theme = "light", owner = true, vaultInitialized = true } = {}) => {
  const state = { imVersion: "0.1.0", imPrevious: "0.0.9", imCompanionConfigured: false, sharedSyncInstalled: true }
  const page = await browser.newPage({ locale: "zh-CN", viewport: { width, height: 900 }, reducedMotion: "reduce", colorScheme: theme })
  page.on("pageerror", (e) => errors.push(e.message))
  const calls = []
  await page.addInitScript(() => localStorage.setItem("steve-lang", "zh-CN"))
  await page.route((u) => u.pathname.startsWith("/api/"), async (route) => {
    const r = route.request()
    const u = new URL(r.url())
    const body = r.method() === "POST" || r.method() === "PUT" ? r.postDataJSON() : undefined
    calls.push({
      method: r.method(),
      path: u.pathname,
      search: u.search,
      ...(body !== undefined ? { body } : {}),
    })
    const json = (data, status = 200) =>
      route.fulfill({ status, contentType: "application/json", body: JSON.stringify(data) })
    if (u.pathname === "/api/shell") return
    if (u.pathname === "/api/plugins") return json(view(owner, state))
    if (u.pathname === "/api/plugins/themes") return json(themes)
    if (u.pathname === "/api/vault/status") {
      return json(
        vaultInitialized
          ? { initialized: true, keychain: "ok", kek_version: 1, passkeys: 0, rotating: false }
          : { initialized: false, keychain: "uninitialized", kek_version: 0, passkeys: 0, rotating: false },
      )
    }
    if (u.pathname === "/api/accounts") {
      return json([{ id: "a1", system: { id: "example", name: "Example", kind: "im" }, party: { id: "me", name: "Lee", type: "person", is_me: true }, kind: "user", handle: "lee", display_name: "Lee · Example", verified: true, confidence: 1, source: "", source_label: "", connection: { id: "c1" }, vault_items: [], revision: 1 }])
    }
    if (u.pathname === "/api/plugins/stores" && r.method() === "POST") return json({ id: "corp-private", private: true })
    if (u.pathname.endsWith("/refresh")) return json({ id: "infranite-steve-extensions", checked: Date.now(), error: null })
    if (r.method() === "PUT" && u.pathname.endsWith("/companion")) {
      if (u.pathname.includes("/example-im/")) state.imCompanionConfigured = true
      return json({ id: "example-gw", scope: "shared", configured: true, config: [], status: { state: "running", pid: 999 } })
    }
    if (r.method() === "POST" && u.pathname === "/api/plugins/installed/local/example-im/rollback") {
      if (body?.version) {
        const cmp = compareSemver(body.version, state.imVersion)
        if (cmp === null || cmp >= 0) {
          return json({ error: "rollback version must be older than the currently installed version" }, 400)
        }
      }
      const next = body?.version ?? state.imPrevious
      state.imPrevious = state.imVersion
      state.imVersion = next
      return json({ version: state.imVersion, previous_version: state.imPrevious, installed: Date.now() })
    }
    if (r.method() === "POST" && u.pathname === "/api/plugins/installed/local/example-im") {
      const next = body?.version ?? "0.2.0"
      state.imPrevious = state.imVersion
      state.imVersion = next
      return json({ version: state.imVersion, previous_version: state.imPrevious, installed: Date.now() })
    }
    if (r.method() === "POST" && u.pathname.endsWith("/rollback")) return json({ version: "0.0.9", previous_version: "0.1.0", installed: Date.now() })
    if (r.method() === "POST" && u.pathname.startsWith("/api/plugins/installed/")) return json({ version: "0.3.0", installed: Date.now() })
    if (r.method() === "DELETE" && u.pathname === "/api/plugins/installed/local/shared-sync") {
      state.sharedSyncInstalled = false
      return json({ ok: true })
    }
    if (r.method() === "DELETE" && u.pathname.startsWith("/api/plugins/installed/")) return json({ ok: true })
    return json({ error: "fixture" }, 404)
  })
  await page.goto(base + `/test/fixtures/settings-panes.html${theme === "dark" ? "?theme=dark" : ""}#/settings/plugins`)
  await page.locator("[data-plugins]").waitFor()
  return { page, calls }
}

const openWithRoutes = async ({ viewFn, width = 1440, theme = "light" }) => {
  const page = await browser.newPage({
    locale: "zh-CN",
    viewport: { width, height: 900 },
    reducedMotion: "reduce",
    colorScheme: theme,
  })
  page.on("pageerror", (e) => errors.push(e.message))
  const calls = []
  await page.addInitScript(() => localStorage.setItem("steve-lang", "zh-CN"))
  await page.route((u) => u.pathname.startsWith("/api/"), async (route) => {
    const r = route.request()
    const u = new URL(r.url())
    const body = r.method() === "POST" || r.method() === "PUT" ? r.postDataJSON() : undefined
    calls.push({ method: r.method(), path: u.pathname, search: u.search, ...(body !== undefined ? { body } : {}) })
    const json = (data, status = 200) => route.fulfill({ status, contentType: "application/json", body: JSON.stringify(data) })
    if (u.pathname === "/api/shell") return
    if (u.pathname === "/api/plugins") return json(viewFn(calls))
    if (u.pathname === "/api/plugins/themes") return json({ themes: [] })
    if (u.pathname === "/api/accounts") return json([])
    if (u.pathname === "/api/plugins/stores/reset" && r.method() === "POST") return json({ ok: true, reset: true })
    if (u.pathname.endsWith("/refresh")) return json({ id: "stale", checked: Date.now(), error: null, error_code: null, needs_refresh: false })
    return json({ ok: true })
  })
  await page.goto(base + `/test/fixtures/settings-panes.html${theme === "dark" ? "?theme=dark" : ""}#/settings/plugins`)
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
    assert.equal(await im.locator('[data-provider-glyph="feishu"]').count(), 1)
    const glyphClass = await im.locator('[data-provider-glyph="feishu"]').getAttribute("class")
    assert.match(glyphClass ?? "", /lucide-messages-square/)
    assert.equal((glyphClass ?? "").includes("lucide-plug"), false)
    assert.equal(await im.locator('[data-connection-state="waiting"]').count(), 1)
    assert.match(await im.locator("[data-connection-error]").innerText(), /connection refused/)
    assert.match(await im.locator("[data-plugin-update-row]").innerText(), /0\.2\.0/)
    assert.match(await im.locator("[data-plugin-update-row]").innerText(), /优化断线重连/)
    assert.equal(await im.locator('[data-plugin-companion="example-gw"][data-companion-state="unconfigured"]').count(), 1)
    // S4-2: Installed card hides internal companion id and PID
    assert.equal((await im.locator('[data-plugin-companion="example-gw"]').innerText()).includes("example-gw"), false)
    assert.equal(
      await page.locator('[data-plugin-down="i1"] [data-plugin-down-link]').getAttribute("data-plugin-down-link"),
      "#/settings/connections/connections/c1",
      "down connection notice routes to #/settings/connections/connections/:id",
    )
    assert.equal(
      await im.locator("[data-plugin-connection-open]").getAttribute("data-plugin-connection-href"),
      "#/settings/connections/connections/c1",
      "active connection row routes to #/settings/connections/connections/:id",
    )

    assert.equal(
      await im.locator('[data-plugin-destination="integrations"]').getAttribute("data-plugin-destination-href"),
      "#/settings/connections/feishu",
    )
    const calendar = page.locator('[data-plugins-installed] [data-plugin="calendar"]')
    assert.equal(await calendar.locator('[data-plugin-destination="integrations"]').count(), 1)
    assert.equal(
      await calendar.locator('[data-plugin-destination="integrations"]').getAttribute("data-plugin-destination-href"),
      "#/settings/connections/calendar",
    )

    /* B1 + S3-1 + S3-4: Detail sheet single companion CTA, directional version switch (install vs rollback), and single-overlay uninstall */
    await im.locator("[data-plugin-detail]").click()
    const sheet = page.locator('[data-plugin-detail-sheet="example-im"]')
    await sheet.waitFor()
    assert.equal(
      await sheet.locator('[data-plugin-detail-destination="integrations"]').getAttribute("data-plugin-detail-destination-href"),
      "#/settings/connections/feishu",
    )
    assert.equal(await sheet.locator("[data-plugin-detail-enable-companion]").count(), 1)
    assert.equal(await sheet.locator('[data-plugin-detail-companion] button').count(), 0, "S3-1: no duplicate enable button inside companion panel")
    assert.equal(await sheet.locator('[data-plugin-detail-connection="c1"]').count(), 1)
    assert.equal(await sheet.locator("[data-plugin-capabilities]").count(), 1)
    assert.equal(await sheet.locator("[data-plugin-config-preview]").count(), 1)
    assert.equal(await sheet.locator('[data-plugin-version-row="0.2.0"]').count(), 1)
    assert.equal(
      await sheet.locator('[data-plugin-version-row="0.3.0-incompatible"] [data-plugin-version-unsupported="min_hub"]').innerText(),
      "需要 Steve ≥ 0.99.0",
    )
    assert.equal(
      await sheet.locator('[data-plugin-version-row="0.0.9"] [data-plugin-version-unsupported="protocol_retired"]').innerText(),
      "不支持协议 v1",
    )
    const mdChangelog = sheet.locator('[data-plugin-version-row="0.2.0"] [data-plugin-version-changelog]')
    await mdChangelog.locator("h3").first().waitFor()
    assert.equal((await mdChangelog.locator("ul li").count()) >= 1, true)
    assert.equal((await mdChangelog.locator('[data-streamdown="strong"], strong').count()) >= 1, true)
    assert.equal((await mdChangelog.locator("code").count()) >= 1, true)
    const mdText = await mdChangelog.innerText()
    assert.equal(mdText.includes("###"), false)
    assert.equal(mdText.includes("**"), false)

    // B1: Clicking newer version (0.2.0) calls POST /installed/... (upgrade), NEVER /rollback
    const switch020 = sheet.locator('[data-plugin-version-switch="0.2.0"]')
    assert.equal(await switch020.getAttribute("data-plugin-version-action"), "upgrade")
    await switch020.click()
    await sheet.locator('[data-plugin-version-row="0.2.0"] [data-plugin-version-switch]').waitFor({ state: "detached" })
    assert.deepEqual(
      calls.find((c) => c.method === "POST" && c.path === "/api/plugins/installed/local/example-im"),
      { method: "POST", path: "/api/plugins/installed/local/example-im", search: "", body: { version: "0.2.0" } },
    )

    // B1: Clicking older version (0.1.0) calls POST .../rollback { version: "0.1.0" }
    const switch010 = sheet.locator('[data-plugin-version-switch="0.1.0"]')
    assert.equal(await switch010.getAttribute("data-plugin-version-action"), "rollback")
    await switch010.click()
    await sheet.locator('[data-plugin-version-row="0.1.0"] [data-plugin-version-switch]').waitFor({ state: "detached" })
    assert.deepEqual(
      calls.find((c) => c.method === "POST" && c.path === "/api/plugins/installed/local/example-im/rollback"),
      { method: "POST", path: "/api/plugins/installed/local/example-im/rollback", search: "", body: { version: "0.1.0" } },
    )

    // B1: Post-rollback previous_version (0.2.0 > 0.1.0) is labeled "切回 v0.2.0" (not 回滚) and row action upgrades via install
    assert.match(await sheet.locator("[data-plugin-rollback]").innerText(), /切回 v0\.2\.0/)
    assert.equal(await sheet.locator('[data-plugin-version-switch="0.2.0"]').getAttribute("data-plugin-version-action"), "upgrade")
    await sheet.locator('[data-plugin-version-switch="0.2.0"]').click()
    await sheet.locator('[data-plugin-version-row="0.2.0"] [data-plugin-version-switch]').waitFor({ state: "detached" })
    // Roll back once more via header button to leave im at 0.1.0 for companion & card tests
    await sheet.locator("[data-plugin-rollback]").click()
    await sheet.locator('[data-plugin-version-row="0.1.0"] [data-plugin-version-switch]').waitFor({ state: "detached" })

    /* S3-4: Uninstall from detail sheet closes the sheet first (no double overlay) */
    await sheet.locator("[data-plugin-detail-uninstall]").click()
    await sheet.waitFor({ state: "detached" })
    const blockedDlg = page.locator('[data-plugin-uninstall-dialog="example-im"]')
    await blockedDlg.waitFor()
    assert.equal(await blockedDlg.locator("[data-plugin-uninstall-blocked]").count(), 1)
    assert.equal(await blockedDlg.locator("[data-plugin-uninstall-confirm]").isDisabled(), true)
    await blockedDlg.locator('[data-slot="alert-dialog-cancel"]').click()
    await blockedDlg.waitFor({ state: "detached" })

    /* Owner configures shared companion daemon via PUT /companion (S4-1: no internal companion id in dialog copy) */
    await im.locator("[data-plugin-companion-configure]").click()
    const compDlg = page.locator('[data-plugin-companion-dialog="example-gw"]')
    await compDlg.waitFor()
    assert.equal((await compDlg.innerText()).includes("example-gw"), false)
    const keyField = compDlg.locator('[data-companion-field="upstream_key"]')
    assert.equal(await keyField.getAttribute("type"), "password")
    await keyField.fill("fixture-secret")
    await compDlg.locator("[data-plugin-companion-save]").click()
    await compDlg.waitFor({ state: "detached" })
    assert.deepEqual(
      calls.find((c) => c.method === "PUT" && c.path === "/api/plugins/installed/local/example-im/companion"),
      { method: "PUT", path: "/api/plugins/installed/local/example-im/companion", search: "", body: { config: { upstream_key: "fixture-secret" } } },
    )
    // S4-2: Card remains quiet (no PID), while Detail Sheet exposes companion id + PID
    await im.locator('[data-plugin-companion="example-gw"][data-companion-state="running"]').waitFor()
    assert.equal((await im.locator('[data-plugin-companion="example-gw"]').innerText()).includes("PID"), false)
    await im.locator("[data-plugin-detail]").click()
    await sheet.waitFor()
    assert.match(await sheet.locator('[data-plugin-detail-companion]').innerText(), /example-gw/)
    assert.equal(await sheet.locator('[data-plugin-detail-companion-pid]').innerText(), "PID 999")
    await sheet.locator('[data-slot="sheet-close"]').click()
    await sheet.waitFor({ state: "detached" })

    /* S2: per_instance companion uninstall omits purge checkbox; shared companion uninstall forwards ?purge_data=true */
    await calendar.locator("[data-plugin-more]").click()
    await page.locator("[data-plugin-uninstall]").click()
    const perInstDlg = page.locator('[data-plugin-uninstall-dialog="calendar"]')
    await perInstDlg.waitFor()
    assert.equal(await perInstDlg.locator("[data-plugin-uninstall-impact]").count(), 1)
    assert.equal(await perInstDlg.locator("[data-plugin-uninstall-purge]").count(), 0, "S2: per_instance has no purge checkbox")
    await perInstDlg.locator('[data-slot="alert-dialog-cancel"]').click()
    await perInstDlg.waitFor({ state: "detached" })

    const sharedSync = page.locator('[data-plugins-installed] [data-plugin="shared-sync"]')
    await sharedSync.locator("[data-plugin-more]").click()
    await page.locator("[data-plugin-uninstall]").click()
    const unDlg = page.locator('[data-plugin-uninstall-dialog="shared-sync"]')
    await unDlg.waitFor()
    assert.equal(await unDlg.locator("[data-plugin-uninstall-purge]").count(), 1)
    await unDlg.locator("[data-plugin-uninstall-purge]").check()
    await unDlg.locator("[data-plugin-uninstall-confirm]").click()
    await unDlg.waitFor({ state: "detached" })
    assert.ok(
      calls.some((c) => c.method === "DELETE" && c.path === "/api/plugins/installed/local/shared-sync" && c.search === "?purge_data=true"),
      "purge_data=true is forwarded on shared companion uninstall",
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

    /* S1-2: Store card shows compatible p.version (0.2.0), not incompatible p.latest (0.3.0-incompatible) */
    assert.equal(await store.locator('[data-plugin="example-im"] [data-plugin-version]').innerText(), "v0.2.0")

    /* S6-4: Store search, kind filter, source filter, and reset */
    await store.locator("[data-plugins-search]").fill("dusk")
    assert.equal(await store.locator('[data-plugin="dusk"]').count(), 1)
    assert.equal(await store.locator('[data-plugin="later"]').count(), 0)
    await store.locator('[data-store-filter="provider"]').click()
    await store.locator("[data-plugins-no-matches]").waitFor()
    await store.locator("[data-plugins-reset-filters]").click()
    await store.locator('[data-plugin="later"]').waitFor()
    await store.locator('[data-store-filter="theme"]').click()
    assert.equal(await store.locator('[data-plugin="dusk"]').count(), 1)
    assert.equal(await store.locator('[data-plugin="example-im"]').count(), 0)
    await store.locator('[data-store-filter="all"]').click()
    await store.locator("[data-plugins-store-filter]").click()
    await page.getByRole("option", { name: "本地插件" }).click()
    await store.locator('[data-store-catalog="infranite-steve-extensions"]').waitFor({ state: "detached" })
    await store.locator("[data-plugins-store-filter]").click()
    await page.getByRole("option", { name: "全部来源" }).click()
    await store.locator('[data-store-catalog="infranite-steve-extensions"]').waitFor()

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
    assert.equal(
      await page.locator('[data-plugin="calendar"] [data-plugin-destination="integrations"]').getAttribute("data-plugin-destination-href"),
      "#/settings/connections/calendar",
    )
    await page.locator('[data-plugins-tab="sources"]').click()
    assert.equal(await page.locator("[data-plugin-add], [data-store-refresh], [data-store-remove], [data-store-address]").count(), 0)
    await page.locator('[data-plugins-tab="installed"]').click()
    await page.locator('[data-plugin="calendar"] [data-plugin-destination="integrations"]').click()
    assert.equal(await page.evaluate(() => location.hash), "#/settings/connections/calendar")
    await page.close()
  }

  /* S5-1 + S6-2: Uninitialized Vault blocks private library token & companion setup cleanly */
  {
    const { page, calls } = await open({ owner: true, vaultInitialized: false })
    await page.locator('[data-plugin="example-im"] [data-plugin-companion-configure]').click()
    await page.locator('[data-plugin-companion-dialog="no-vault"]').waitFor()
    assert.equal(await page.locator("[data-go-enable-vault]").count(), 1)
    await page.locator('[data-plugin-companion-dialog="no-vault"] button').first().click()
    await page.locator('[data-plugin-companion-dialog="no-vault"]').waitFor({ state: "detached" })

    await page.locator('[data-plugins-tab="sources"]').click()
    await page.locator("[data-plugin-add-auth-toggle]").click()
    await page.locator("[data-plugin-add-no-vault]").waitFor()
    assert.equal(await page.locator("[data-plugin-add-no-vault] [data-go-enable-vault]").count(), 1)
    await page.locator("[data-plugin-add-address]").fill("https://plugins.example.org/private.json")
    await page.locator("[data-plugin-add-token]").fill("secret-token")
    assert.equal(await page.locator("[data-plugin-add-go]").isDisabled(), true)
    assert.equal(calls.filter((c) => c.method === "POST" || c.method === "PUT").length, 0)
    await page.close()
  }

  /* #/settings/connections: Hub-managed provider plugin shared-companion prerequisite + optional-blank connect */
  const openIntegrations = async ({
    width = 1280,
    theme = "light",
    owner = true,
    initialConfigured = false,
    vaultInitialized = true,
    failCalOnce = false,
  } = {}) => {
    let companionConfigured = initialConfigured
    let connected = false
    let calConnected = false
    let shouldFailCal = failCalOnce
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
            plugin({
              id: "cal-sync",
              name: text("Cal Sync", "日历同步插件"),
              summary: text("Per-instance calendar connector", "按连接运行的日历插件"),
              kind: "provider",
              platform: "cal-sync",
              platform_name: text("Cal Sync", "日历同步"),
              identities: ["self", "bot"],
              has_companion: true,
              version: "1.0.0",
              installed: {
                version: "1.0.0",
                installed: 1,
                has_companion: true,
                config: [
                  { key: "api_key", label: text("API key", "访问密钥"), required: true, secret: true },
                  { key: "endpoint_note", label: text("Server note", "服务备注"), required: false, secret: false },
                ],
                companion: {
                  id: "cal-sidecar",
                  scope: "per_instance",
                  configured: true,
                  config: [{ key: "poll_url", label: text("Poll URL", "轮询地址"), required: true, secret: false }],
                },
              },
              connections: calConnected
                ? [{ instance: "inst_cal_1", connection: "con_cal_1", status: { state: "running" } }]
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
        ...(calConnected
          ? [
              {
                id: "cal-sync",
                name: "日历同步",
                status: "supported",
                adapters: [],
                areas: [{ area: "channel", state: "supported" }],
                connections: [
                  {
                    id: "con_cal_1",
                    account_id: "acc_cal_1",
                    adapter: "ext_ws",
                    adapter_name: "External channel",
                    provider: "cal-sync",
                    provider_name: "日历同步",
                    plugin_id: "cal-sync",
                    identity: "bot",
                    name: "日历机器人",
                    handle: "cal:bot_1",
                    status: "ok",
                    installed: true,
                    health: { last_ok: Date.now() - 5_000, last_error: "", error_at: 0 },
                    last_sync: Date.now() - 5_000,
                    caps: ["msg.receive"],
                    available_caps: ["msg.receive"],
                    capabilities: [{ area: "channel", state: "on", missing_scopes: [], suggested_scopes: [], caps: ["msg.receive"] }],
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
        return json(
          vaultInitialized
            ? { initialized: true, keychain: "ok", kek_version: 1, passkeys: 0, rotating: false }
            : { initialized: false, keychain: "uninitialized", kek_version: 0, passkeys: 0, rotating: false },
        )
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
      if (r.method() === "POST" && u.pathname === "/api/plugins/installed/private-lib/cal-sync/connect") {
        if (shouldFailCal) {
          shouldFailCal = false
          return json({ error: "upstream rate limit" }, 500)
        }
        calConnected = true
        return json({ instance: "inst_cal_1", connection: "con_cal_1" })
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
    await page.goto(`${base}/test/fixtures/connections-by-domain.html${q}#/settings/connections`)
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

  /* Owner enables zero-field shared companion directly from #/settings/connections row (auto-continues to connect) */
  {
    const { page, calls } = await openIntegrations({ owner: true, initialConfigured: false })
    assert.equal(
      calls.filter((c) => c.method === "GET" && c.path === "/api/plugins").length,
      1,
      "overview must fetch /api/plugins once",
    )
    // S3-2: Owner sees only "Enable companion" on unconfigured shared-companion row (no duplicate "+ Connect")
    assert.equal(await page.locator('[data-integrations-plugin-companion="bridge-im"]').count(), 1)
    assert.equal(await page.locator('[data-integrations-plugin-connect="bridge-im"]').count(), 0)
    await page.locator('[data-integrations-plugin-companion="bridge-im"]').click()

    /* Transition directly into zero-field CompanionConfigDialog (S4-1: no internal id exposed) */
    const compDlg = page.locator('[data-plugin-companion-dialog="bridge-gateway"]')
    await compDlg.waitFor()
    assert.equal(await compDlg.locator("[data-companion-no-fields]").count(), 1)
    assert.equal((await compDlg.innerText()).includes("bridge-gateway"), false)
    await compDlg.locator("[data-plugin-companion-save]").click()
    await compDlg.waitFor({ state: "detached" })
    assert.deepEqual(
      calls.find((c) => c.method === "PUT" && c.path === "/api/plugins/installed/private-lib/bridge-im/companion"),
      { method: "PUT", path: "/api/plugins/installed/private-lib/bridge-im/companion", body: { config: {} } },
    )

    /* Connect dialog opens automatically with optional fields blank, submit enabled, and no raw endpoint/id (S4-1) */
    const connDlg = page.locator('[data-plugin-connect-dialog="bridge-im"]')
    await connDlg.waitFor()
    assert.equal(await connDlg.locator("[data-plugin-connect-companion-ready]").count(), 1)
    assert.equal((await connDlg.innerText()).includes("18440"), false)
    assert.equal((await connDlg.innerText()).includes("bridge-gateway"), false)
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
    await page.goto(`${base}/test/fixtures/connections-by-domain.html#/settings/connections/example`)
    await page.locator('[data-provider-page="example"] [data-provider-plugins]').waitFor()
    assert.equal(await page.locator('[data-provider-plugins] [data-integrations-plugin="bridge-im"]').count(), 1)
    await page.close()
  }

  /* S1-1 + S6-3: Non-shared plugin hides shared-companion optional hint, supports bot identity + per_instance fields + error retention */
  {
    const { page, calls } = await openIntegrations({ owner: true, initialConfigured: true, failCalOnce: true })
    await page.locator('[data-integrations-plugin-connect="cal-sync"]').click()
    const calDlg = page.locator('[data-plugin-connect-dialog="cal-sync"]')
    await calDlg.waitFor()
    assert.equal(await calDlg.locator("[data-plugin-optional-hint]").count(), 0, "S1-1: non-shared plugin omits shared companion hint")
    assert.equal((await calDlg.innerText()).includes("cal-sidecar"), false)

    await calDlg.locator('[data-plugin-identity-opt="bot"]').click()
    await calDlg.locator('[data-plugin-field="api_key"]').fill("cal-secret")
    await calDlg.locator('[data-plugin-companion-field="poll_url"]').fill("https://cal.example/ics")
    await calDlg.locator("[data-plugin-connect-submit]").click()
    await calDlg.locator("[data-plugin-connect-error]").waitFor()
    assert.match(await calDlg.locator("[data-plugin-connect-error]").innerText(), /upstream rate limit/)
    assert.equal(await calDlg.locator('[data-plugin-field="api_key"]').inputValue(), "cal-secret")
    assert.equal(await calDlg.locator('[data-plugin-companion-field="poll_url"]').inputValue(), "https://cal.example/ics")

    await calDlg.locator("[data-plugin-connect-submit]").click()
    await page.locator('[data-connection-detail="con_cal_1"]').waitFor()
    assert.deepEqual(
      calls.filter((c) => c.method === "POST" && c.path === "/api/plugins/installed/private-lib/cal-sync/connect").at(-1),
      {
        method: "POST",
        path: "/api/plugins/installed/private-lib/cal-sync/connect",
        body: {
          config: { api_key: "cal-secret" },
          identity: "bot",
          companion_config: { poll_url: "https://cal.example/ics" },
        },
      },
    )
    await page.close()
  }

  /* S6-2: Uninitialized Vault blocks PluginConnectDialog cleanly with zero connect requests */
  {
    const { page, calls } = await openIntegrations({ owner: true, initialConfigured: true, vaultInitialized: false })
    await page.locator('[data-integrations-plugin-connect="cal-sync"]').click()
    await page.locator('[data-plugin-connect-dialog="no-vault"]').waitFor()
    assert.equal(await page.locator("[data-go-enable-vault]").count(), 1)
    assert.equal(calls.filter((c) => c.path.endsWith("/connect")).length, 0)
    await page.close()
  }

  /* Issue #980: stale cached index shows needs_refresh badge & structured error; invalid library list offers Reset libraries for owner */
  {
    let staleRefreshed = false
    const { page, calls } = await openWithRoutes({
      viewFn: (c) => {
        if (c.some((x) => x.method === "POST" && x.path === "/api/plugins/stores/stale/refresh")) staleRefreshed = true
        return {
          target: "aarch64-apple-darwin",
          owner: true,
          stores: [
            {
              id: "stale",
              name: staleRefreshed ? text("Stale Lib", "已恢复库") : null,
              checked: staleRefreshed ? Date.now() : null,
              needs_refresh: !staleRefreshed,
              official: false,
              private: false,
              plugins: [],
              address: "https://plugins.example.org/steve-store.json",
              error: staleRefreshed ? null : "the index: missing field `latest`",
              error_code: staleRefreshed ? null : "stale_index_cache",
            },
          ],
        }
      },
    })
    await page.locator("[data-plugins]").waitFor()
    await page.locator('[data-plugin-store-failed="stale"]').waitFor()
    await page.locator('[data-plugins-tab="sources"]').click()
    const row = page.locator('[data-plugin-store="stale"]')
    assert.equal(await row.getAttribute("data-store-needs-refresh"), "true")
    assert.equal(await row.locator("[data-store-needs-refresh-badge]").count(), 1)
    assert.equal(await row.locator("[data-store-error]").getAttribute("data-store-error-code"), "stale_index_cache")
    await row.locator("[data-store-refresh]").click()
    await page.waitForFunction(() => document.querySelector('[data-plugin-store="stale"]')?.getAttribute("data-store-needs-refresh") === "false")
    assert.ok(calls.some((c) => c.method === "POST" && c.path === "/api/plugins/stores/stale/refresh"))
    await page.close()
  }
  {
    const { page } = await openWithRoutes({
      viewFn: () => ({
        target: "aarch64-apple-darwin",
        owner: false,
        stores: [
          {
            id: "stale-member",
            name: null,
            checked: null,
            needs_refresh: true,
            error_code: "stale_index_cache",
            official: false,
            private: false,
            plugins: [],
            failed: true,
          },
        ],
      }),
    })
    await page.locator("[data-plugins]").waitFor()
    await page.locator('[data-plugin-store-failed="stale-member"]').waitFor()
    await page.locator('[data-plugins-tab="sources"]').click()
    const row = page.locator('[data-plugin-store="stale-member"]')
    assert.equal(await row.getAttribute("data-store-needs-refresh"), "true")
    assert.equal(await row.locator("[data-store-error]").getAttribute("data-store-error-code"), "stale_index_cache")
    await page.close()
  }
  {
    let resetDone = false
    const { page, calls } = await openWithRoutes({
      viewFn: () =>
        resetDone
          ? { target: "aarch64-apple-darwin", owner: true, stores: [] }
          : {
              target: "aarch64-apple-darwin",
              owner: true,
              stores: [],
              stores_error: { code: "invalid_store_list", detail: "expected `,` or `]` at line 1 column 4" },
            },
    })
    await page.route("**/api/plugins/stores/reset", async (route) => {
      calls.push({ method: route.request().method(), path: "/api/plugins/stores/reset", search: "" })
      resetDone = true
      await route.fulfill({ status: 200, contentType: "application/json", body: JSON.stringify({ ok: true, reset: true }) })
    })
    await page.locator("[data-plugins-stores-invalid]").waitFor()
    assert.equal(await page.locator("[data-plugins-stores-detail]").count(), 1)
    await page.locator("[data-plugins-reset-stores]").click()
    await page.locator("[data-plugins-reset-stores-confirm]").click()
    await page.locator("[data-plugins]").waitFor()
    assert.ok(calls.some((c) => c.method === "POST" && c.path === "/api/plugins/stores/reset"))
    await page.close()
  }
  {
    const { page } = await openWithRoutes({
      viewFn: () => ({
        target: "aarch64-apple-darwin",
        owner: false,
        stores: [],
        stores_error: { code: "invalid_store_list" },
      }),
    })
    await page.locator("[data-plugins-stores-invalid]").waitFor()
    assert.equal(await page.locator("[data-plugins-stores-detail]").count(), 0)
    assert.equal(await page.locator("[data-plugins-reset-stores]").count(), 0)
    await page.close()
  }

  /* Unsupported pre-v2 plugin leftovers: visible with empty installed list & with broken stores.json,
   * owner-only single Delete action with confirmation dialog, temporarily unreadable and in-use rows
   * blocked even for owner, member read-only, dual-theme 1280 + 390 screenshots. */
  {
    let leftovers = [
      { kind: "install", key: "legacy-store/example-chat-v1", store: "legacy-store", plugin: "example-chat-v1", reason: "invalid_manifest", removable: true },
      { kind: "install", key: "archive-store/sample-driver", store: "archive-store", plugin: "sample-driver", reason: "missing_manifest", removable: true },
      { kind: "instance", key: "inst_legacy_019a", id: "inst_legacy_019a", reason: "invalid_manifest", removable: true },
      { kind: "instance", key: "inst_io_busy", id: "inst_io_busy", reason: "temporarily_unreadable", removable: false },
      { kind: "instance", key: "inst_in_use", id: "inst_in_use", reason: "unreadable", removable: false },
    ]
    const removedBodies = []
    const { page } = await openWithRoutes({
      width: 1280,
      theme: "light",
      viewFn: () => ({
        target: "aarch64-apple-darwin",
        owner: true,
        stores: [],
        leftovers,
      }),
    })
    await page.route("**/api/plugins/leftovers/remove", async (route) => {
      const body = route.request().postDataJSON()
      removedBodies.push(body)
      leftovers = leftovers.filter((item) =>
        body.kind === "install"
          ? !(item.kind === "install" && item.store === body.store && item.plugin === body.plugin)
          : !(item.kind === "instance" && item.id === body.id),
      )
      await route.fulfill({
        status: 200,
        contentType: "application/json",
        body: JSON.stringify({ ok: true, revoked_vault_items: body.kind === "instance" ? 1 : 0 }),
      })
    })
    await page.locator("[data-plugins-leftovers]").waitFor()
    await page.locator("[data-plugins-leftovers-notice]").waitFor()
    const lightOver = await page.evaluate(() => document.documentElement.scrollWidth - window.innerWidth)
    assert.ok(lightOver <= 0, `plugins leftovers light 1280: ${lightOver}px wider than the screen`)
    assert.equal(await page.locator("[data-plugin-leftover]").count(), 5)
    assert.equal(await page.locator("[data-leftover-remove]").count(), 3)
    assert.equal(await page.locator('[data-leftover-remove="inst_io_busy"]').count(), 0)
    assert.equal(
      await page.locator('[data-plugin-leftover="inst_io_busy"]').getAttribute("data-leftover-removable"),
      "false",
    )
    assert.equal(await page.locator('[data-leftover-remove="inst_in_use"]').count(), 0)
    assert.equal(
      await page.locator('[data-plugin-leftover="inst_in_use"]').getAttribute("data-leftover-removable"),
      "false",
    )
    assert.ok(
      (await page.locator('[data-plugin-leftover="inst_in_use"]').textContent())?.includes("仍在使用"),
      "expected in-use leftover row to display '仍在使用' badge",
    )
    if (shots) await page.screenshot({ path: `${shots}/plugins-leftovers-light-1280.png`, fullPage: true })

    // Remove the legacy instance and confirm exact typed payload + row disappearance.
    await page.locator('[data-leftover-remove="inst_legacy_019a"]').click()
    await page.locator('[data-leftover-remove-dialog="inst_legacy_019a"]').waitFor()
    await page.locator("[data-leftover-remove-confirm]").click()
    await page.locator('[data-plugin-leftover="inst_legacy_019a"]').waitFor({ state: "detached" })
    assert.deepEqual(removedBodies[0], { kind: "instance", id: "inst_legacy_019a" })

    // Remove one legacy install and verify exact typed payload.
    await page.locator('[data-leftover-remove="legacy-store/example-chat-v1"]').click()
    await page.locator("[data-leftover-remove-confirm]").click()
    await page.locator('[data-plugin-leftover="legacy-store/example-chat-v1"]').waitFor({ state: "detached" })
    assert.deepEqual(removedBodies[1], { kind: "install", store: "legacy-store", plugin: "example-chat-v1" })
    await page.close()
  }
  {
    const mockLeftovers = [
      { kind: "install", key: "legacy-store/example-chat-v1", store: "legacy-store", plugin: "example-chat-v1", reason: "invalid_manifest", removable: true },
      { kind: "install", key: "archive-store/sample-driver", store: "archive-store", plugin: "sample-driver", reason: "missing_manifest", removable: true },
      { kind: "instance", key: "inst_legacy_019a", id: "inst_legacy_019a", reason: "invalid_manifest", removable: true },
      { kind: "instance", key: "inst_io_busy", id: "inst_io_busy", reason: "temporarily_unreadable", removable: false },
      { kind: "instance", key: "inst_in_use", id: "inst_in_use", reason: "unreadable", removable: false },
    ]
    for (const [theme, width] of [["dark", 1280], ["light", 390], ["dark", 390]]) {
      const { page } = await openWithRoutes({
        width,
        theme,
        viewFn: () => ({
          target: "aarch64-apple-darwin",
          owner: true,
          stores: [],
          leftovers: mockLeftovers,
        }),
      })
      await page.locator("[data-plugins-leftovers]").waitFor()
      const over = await page.evaluate(() => document.documentElement.scrollWidth - window.innerWidth)
      assert.ok(over <= 0, `plugins leftovers ${theme} ${width}: ${over}px wider than the screen`)
      if (shots) {
        await page.screenshot({ path: `${shots}/plugins-leftovers-${theme}-${width}.png`, fullPage: true })
      }
      await page.close()
    }
    // Non-owner sees the read-only leftovers section with zero Delete buttons.
    const { page: memberPage } = await openWithRoutes({
      viewFn: () => ({
        target: "aarch64-apple-darwin",
        owner: false,
        stores: [],
        leftovers: mockLeftovers,
      }),
    })
    await memberPage.locator("[data-plugins-leftovers]").waitFor()
    assert.equal(await memberPage.locator("[data-plugin-leftover]").count(), 5)
    assert.equal(await memberPage.locator("[data-leftover-remove]").count(), 0)
    await memberPage.close()

    // Invalid stores.json recovery view still exposes leftovers so owners can remove deterministic entries.
    const { page: brokenPage } = await openWithRoutes({
      viewFn: () => ({
        target: "aarch64-apple-darwin",
        owner: true,
        stores: [],
        leftovers: mockLeftovers,
        stores_error: { code: "invalid_store_list", detail: "unexpected EOF" },
      }),
    })
    await brokenPage.locator("[data-plugins-stores-invalid]").waitFor()
    await brokenPage.locator("[data-plugins-leftovers]").waitFor()
    assert.equal(await brokenPage.locator("[data-leftover-remove]").count(), 3)
    assert.equal(await brokenPage.locator('[data-leftover-remove="inst_io_busy"]').count(), 0)
    assert.equal(await brokenPage.locator('[data-leftover-remove="inst_in_use"]').count(), 0)
    await brokenPage.close()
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
