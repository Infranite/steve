// Browser E2E test for colocated local Node drain & switch-now on #/devices/nodes/local/version,
// Overview/NodeDetail action parity, owner-only button visibility, and non-draining useNow(false) clock updates.
import assert from "node:assert/strict"
import { mkdir } from "node:fs/promises"
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright")

const base = process.env.STEVE_TEST_WEB || "http://127.0.0.1:5198"
const browser = await chromium.launch({
  headless: true,
  ...(process.env.PLAYWRIGHT_EXECUTABLE ? { executablePath: process.env.PLAYWRIGHT_EXECUTABLE } : {}),
})

const errors = []
const writes = []

const HUB = "0.2.112"
const FP = "9e3f5a07c21b84d60f9a77e3b10c4d52"
const NOW = Date.now()
const MIN = 60_000

let localUpdating = {
  running: 2,
  from_version: "0.2.109",
  to_version: HUB,
  draining_since: NOW - 240_000,
  switching: false,
}

let offlineSince = NOW - 65_000
let pollRev = 0

function makeNodes() {
  return [
    {
      node_id: "local",
      name: "Hub local",
      fingerprint: FP,
      state: "active",
      linked: true,
      local: true,
      max_sessions: 4,
      running: localUpdating ? localUpdating.running : 0,
      waiting: 0,
      last_seen: NOW - 1_000 + pollRev,
      offline: null,
      link: { route: "loopback", via: "local", tls: false, since: NOW - 3_600_000, latency_ms: 1, latency_at: NOW - 1_000 },
      host: { hostname: "hub.local", os: "macos", os_name: "macOS", os_version: "26.1", arch: "aarch64", cpus: 12, mem_total: 36 * 2 ** 30 },
      node_version: localUpdating ? "0.2.109" : HUB,
      hub_version: HUB,
      local_updating: localUpdating,
      upgrade: { build: { version: localUpdating ? "0.2.109" : HUB, commit: "abc", target: "aarch64-apple-darwin" }, policy: "notify", own_policy: null, can: false, reason: "local", latest: null },
    },
    {
      node_id: "n-offline",
      name: "studio-imac",
      fingerprint: FP,
      state: "active",
      linked: false,
      local: false,
      max_sessions: 4,
      running: 0,
      waiting: 0,
      last_seen: offlineSince,
      offline: { reason: "unreachable", since: offlineSince, duration_ms: 65_000 },
      link: { route: "lan", via: "direct", tls: false, since: 0, latency_ms: null, latency_at: null },
      host: { hostname: "imac.local", os: "macos", os_version: "15.6", arch: "x86_64", cpus: 8, mem_total: 16 * 2 ** 30 },
      upgrade: { build: { version: HUB, commit: "def", target: "x86_64-apple-darwin" }, policy: "notify", own_policy: null, can: false, reason: "current", latest: null },
    },
  ]
}

const json = (route, body, status = 200) => route.fulfill({ status, contentType: "application/json", body: JSON.stringify(body) })

async function wireRoutes(page) {
  page.on("pageerror", (e) => errors.push(e.message))
  await page.route("**/*", async (route) => {
    const req = route.request(), url = new URL(req.url()), p = url.pathname
    if (url.origin !== base) return route.abort("blockedbyclient")
    if (!p.startsWith("/api/")) return route.continue()
    if (req.method() !== "GET") writes.push(`${req.method()} ${p}`)
    if (p === "/api/nodes") return json(route, { hub_version: HUB, nodes: makeNodes() })
    if (p === "/api/devices") return json(route, { devices: [], runtimes: [] })
    if (p === "/api/vitals") return json(route, { nodes: {} })
    if (p === "/api/node-harnesses") return json(route, { nodes: {} })
    if (p.startsWith("/api/node-harness-updates/")) return json(route, { report: { node: "local", checking: false, harnesses: [] }, runs: {}, retryable_unknown: [], auto_upgrade: { enabled: false, harnesses: {} }, at: NOW, error: null, code: null })
    if (p === "/api/nodes/local/upgrade/switch" && req.method() === "POST") {
      assert.ok(localUpdating && !localUpdating.switching)
      localUpdating = { ...localUpdating, switching: true }
      return json(route, { operation: "local_switch" }, 202)
    }
    if (p === "/api/nodes/upgrade-default") return json(route, { policy: "notify", hub: { version: HUB, commit: "abc", target: "x" }, drain_secs: 1800, health_secs: 180 })
    if (p === "/api/node-context") return json(route, { owner_context: "off" })
    if (p === "/api/node-tags") return json(route, { tags: {} })
    if (p === "/api/access") return json(route, { tokens: [], clients: [], current: null })
    if (p === "/api/system/health") return json(route, { status: "ok", warnings: [] })
    return json(route, {}, 404)
  })
}

async function shot(page, name) {
  if (!process.env.STEVE_TEST_SHOTS) return
  await mkdir(process.env.STEVE_TEST_SHOTS, { recursive: true })
  await page.screenshot({ path: `${process.env.STEVE_TEST_SHOTS}/${name}`, fullPage: true, animations: "disabled" })
}

try {
  // 1. Owner lands directly on #/devices/nodes/local/version (from banner link) and sees "立即切换" button
  const ownerPage = await browser.newPage({ locale: "zh-CN", viewport: { width: 1360, height: 960 } })
  ownerPage.setDefaultTimeout(12_000)
  await wireRoutes(ownerPage)

  await ownerPage.goto(base + "/test/fixtures/devices.html?strict#/devices/nodes/local/version")
  await ownerPage.locator('[data-node-panel="version"]').waitFor()
  await ownerPage.locator('[data-node-upgrade="builtInUpdating"]').waitFor()
  await ownerPage.locator('[data-upgrade-drain]').waitFor()
  const switchBtn = ownerPage.locator('[data-node-upgrade-switch]')
  await switchBtn.getByText("立即切换（中断 2 个会话）", { exact: true }).waitFor()
  await shot(ownerPage, "local-version-owner-draining.png")

  // Clicking "立即切换" calls POST /api/nodes/local/upgrade/switch (never /upgrade) and transitions UI to switching
  await switchBtn.click()
  await ownerPage.waitForFunction(() => document.querySelector("[data-node-upgrade-switch]") === null)
  assert.deepEqual(writes, ["POST /api/nodes/local/upgrade/switch"])
  await ownerPage.locator('[data-node-upgrade="builtInUpdating"]').getByText("正在切换。被中断的会话会在 Node 重启后接着做。", { exact: true }).waitFor()
  await shot(ownerPage, "local-version-owner-switching.png")

  // 2. Owner also sees switch action on Overview and NodeDetail Overview while draining
  localUpdating = { ...localUpdating, switching: false }
  await ownerPage.goto(base + "/test/fixtures/devices.html?strict#/devices/nodes/local")
  await ownerPage.locator('[data-node-action="upgradeRunning"] [data-node-action-run="switchUpgradeNow"]').waitFor()
  await ownerPage.goto(base + "/test/fixtures/devices.html?strict#/devices/overview")
  await ownerPage.locator('[data-attention-switch-local]').waitFor()
  await ownerPage.close()

  // 3. Non-owner (?member) never sees the "立即切换" button on Version tab, NodeDetail Overview, or Overview
  const memberPage = await browser.newPage({ locale: "zh-CN", viewport: { width: 1360, height: 960 } })
  memberPage.setDefaultTimeout(12_000)
  await wireRoutes(memberPage)

  await memberPage.goto(base + "/test/fixtures/devices.html?strict&member#/devices/nodes/local/version")
  await memberPage.locator('[data-node-panel="version"]').waitFor()
  await memberPage.locator('[data-node-upgrade="builtInUpdating"]').waitFor()
  assert.equal(await memberPage.locator('[data-node-upgrade-switch]').count(), 0, "member must not see switch-now button on Version tab")
  await shot(memberPage, "local-version-member-draining.png")

  await memberPage.goto(base + "/test/fixtures/devices.html?strict&member#/devices/nodes/local")
  await memberPage.locator('[data-node-action="upgradeRunning"]').waitFor()
  assert.equal(await memberPage.locator('[data-node-action-run="switchUpgradeNow"]').count(), 0, "member must not see switchUpgradeNow action")

  await memberPage.goto(base + "/test/fixtures/devices.html?strict&member#/devices/overview")
  await memberPage.locator('[data-attention-row="local"]').waitFor()
  assert.equal(await memberPage.locator('[data-attention-switch-local]').count(), 0, "member must not see overview switch-now button")
  await memberPage.close()

  // 4. Non-draining useNow(false) must NOT freeze timestamps at mount on OverviewTab
  localUpdating = null
  const clockPage = await browser.newPage({ locale: "zh-CN", viewport: { width: 1360, height: 960 } })
  clockPage.setDefaultTimeout(12_000)
  await clockPage.addInitScript(() => {
    const origNow = Date.now.bind(Date)
    window.__nowShiftMs = 0
    Date.now = () => origNow() + window.__nowShiftMs
  })
  await wireRoutes(clockPage)

  await clockPage.goto(base + "/test/fixtures/devices.html?strict#/devices/overview")
  const offlineRow = clockPage.locator('[data-attention-row="n-offline"]')
  await offlineRow.waitFor()
  const initialOfflineText = await offlineRow.innerText()
  assert.match(initialOfflineText, /1 分钟/, `expected initial ~1m offline duration, got: ${initialOfflineText}`)

  await clockPage.evaluate((delta) => { window.__nowShiftMs += delta }, 5 * MIN)
  pollRev += 1
  await clockPage.evaluate(() => document.dispatchEvent(new Event("visibilitychange")))
  await clockPage.waitForFunction(() => {
    const el = document.querySelector('[data-attention-row="n-offline"]')
    return el && /6 分钟/.test(el.textContent || "")
  })
  await clockPage.close()

  assert.deepEqual(errors, [])
  process.stdout.write("Local node drain: Version tab switch-now, owner/member gating, and non-frozen useNow(false) passed\n")
} finally {
  await browser.close()
}
