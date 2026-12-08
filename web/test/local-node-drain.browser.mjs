// Browser E2E test for colocated local Node drain & switch-now on #/settings/mydevices/nodes/local/settings,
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
// Seed offline duration at exactly 1m so Math.round(d / MIN) formats as 1m before shifting.
const INITIAL_OFFLINE_MS = 60_000
// Advance the fake page clock by 5m to verify non-draining timestamps move from 1m to 6m.
const CLOCK_SHIFT_MS = 5 * MIN

let localUpdating = {
  running: 2,
  from_version: "0.2.109",
  to_version: HUB,
  draining_since: NOW - 240_000,
  switching: false,
}

let offlineSince = NOW - INITIAL_OFFLINE_MS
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
      queued_sessions: 1,
      last_seen: offlineSince,
      offline: { reason: "unreachable", since: offlineSince, duration_ms: INITIAL_OFFLINE_MS },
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
    if (p === "/api/nodes/maintenance-log") return json(route, { entries: [] })
    if (/^\/api\/nodes\/[^/]+\/dispatch$/.test(p)) return json(route, { node_id: p.split("/")[3], bots: [] })
    if (p === "/api/devices") return json(route, { devices: [], runtimes: [] })
    if (p === "/api/vitals") return json(route, { nodes: {} })
    if (p === "/api/node-harnesses") return json(route, { nodes: {} })
    if (p.startsWith("/api/node-harness-updates/")) return json(route, { report: { node: "local", checking: false, harnesses: [] }, runs: {}, auto_failed: {}, retryable_unknown: [], auto_upgrade: { enabled: true, harnesses: {} }, at: NOW, error: null, code: null })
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
    if (p === "/api/system/health-watch") return json(route, { swept_at: NOW, active: [], recent_reclaims: [], thresholds: { sweep_interval_secs: 60, channel_inbound_silence_hours: 24, channel_startup_grace_hours: 24, outbound_consecutive_fails: 3, outbound_failure_window_hours: 24, disk_low_bytes: 42949672960, disk_floor_bytes: 10737418240, disk_hysteresis_bytes: 2147483648, node_offline_mins: 15, node_version_grace_mins: 30, orphan_min_age_secs: 120, orphan_scan_every_sweeps: 5 } })
    return json(route, {}, 404)
  })
}

async function shot(page, name) {
  if (!process.env.STEVE_TEST_SHOTS) return
  await mkdir(process.env.STEVE_TEST_SHOTS, { recursive: true })
  await page.screenshot({ path: `${process.env.STEVE_TEST_SHOTS}/${name}`, fullPage: true, animations: "disabled" })
}

try {
  // 1. Owner lands directly on #/settings/mydevices/nodes/local/settings (from banner link) and sees "立即切换" button
  const ownerPage = await browser.newPage({ locale: "zh-CN", viewport: { width: 1360, height: 960 } })
  ownerPage.setDefaultTimeout(12_000)
  await wireRoutes(ownerPage)

  await ownerPage.goto(base + "/test/fixtures/devices.html?strict#/settings/mydevices/nodes/local/settings")
  await ownerPage.locator('[data-node-panel="settings"]').waitFor()
  await ownerPage.locator('[data-node-upgrade="builtInUpdating"]').waitFor()
  await ownerPage.locator('[data-upgrade-drain]').waitFor()
  const switchBtn = ownerPage.locator('[data-node-upgrade-switch]')
  await switchBtn.getByText("立即切换（中断 2 个会话）", { exact: true }).waitFor()
  await shot(ownerPage, "local-version-owner-draining.png")

  // Clicking "立即切换" calls POST /api/nodes/local/upgrade/switch (never /upgrade) and transitions UI to forced switching copy
  await switchBtn.click()
  await ownerPage.waitForFunction(() => document.querySelector("[data-node-upgrade-switch]") === null)
  assert.deepEqual(writes, ["POST /api/nodes/local/upgrade/switch"])
  await ownerPage.locator('[data-node-upgrade="builtInUpdating"]').getByText("正在立即切换。排队中的新工作会在 Node 重启后继续；被强制中断的运行中会话可能停留在结果未知状态，需在重启后查看并手动恢复。", { exact: true }).waitFor()
  await shot(ownerPage, "local-version-owner-switching.png")

  // Forced switching on NodeDetail Overview shows truthful recovery semantics
  await ownerPage.goto(base + "/test/fixtures/devices.html?strict#/settings/mydevices/nodes/local")
  await ownerPage.locator('[data-node-action="upgradeRunning"]').getByText(`正在强制把本机 Node 切换到 ${HUB}。排队中的新工作会在重启后继续；被强制中断的运行中会话可能停留在结果未知状态，需在重启后查看并手动恢复。`, { exact: true }).waitFor()
  await shot(ownerPage, "local-overview-forced-switching.png")

  // Natural drained switching (running == 0) never claims sessions were forcibly interrupted
  localUpdating = { ...localUpdating, running: 0, switching: true }
  await ownerPage.goto(base + "/test/fixtures/devices.html?strict#/settings/mydevices/nodes/local/settings")
  await ownerPage.locator('[data-node-upgrade="builtInUpdating"]').getByText("正在切换到新版本。排队中的新工作会在 Node 重启后继续。", { exact: true }).waitFor()
  assert.equal(await ownerPage.locator('[data-node-upgrade-switch]').count(), 0)
  const naturalVersionText = await ownerPage.locator('[data-node-upgrade="builtInUpdating"]').innerText()
  assert.ok(!naturalVersionText.includes("被强制中断") && !naturalVersionText.includes("结果未知"), `natural drained switching must not show interruption copy: ${naturalVersionText}`)
  await shot(ownerPage, "local-version-natural-switching.png")

  await ownerPage.goto(base + "/test/fixtures/devices.html?strict#/settings/mydevices/nodes/local")
  await ownerPage.locator('[data-node-action="upgradeRunning"]').getByText(`正在把本机 Node 切换到 ${HUB}，排队中的新工作会在重启后继续。`, { exact: true }).waitFor()
  const naturalOverviewText = await ownerPage.locator('[data-node-action="upgradeRunning"]').innerText()
  assert.ok(!naturalOverviewText.includes("被强制中断") && !naturalOverviewText.includes("结果未知"), `natural drained overview must not show interruption copy: ${naturalOverviewText}`)

  // 2. Owner also sees switch action on Overview and NodeDetail Overview while draining
  localUpdating = { ...localUpdating, running: 2, switching: false }
  await ownerPage.goto(base + "/test/fixtures/devices.html?strict#/settings/mydevices/nodes/local")
  await ownerPage.locator('[data-node-action="upgradeRunning"] [data-node-action-run="switchUpgradeNow"]').waitFor()
  await ownerPage.goto(base + "/test/fixtures/devices.html?strict#/settings/mydevices")
  await ownerPage.locator('[data-attention-switch-local]').waitFor()
  await ownerPage.close()

  // 3. Non-owner (?member) never sees the "立即切换" button on Settings tab, NodeDetail Overview, or Overview
  const memberPage = await browser.newPage({ locale: "zh-CN", viewport: { width: 1360, height: 960 } })
  memberPage.setDefaultTimeout(12_000)
  await wireRoutes(memberPage)

  await memberPage.goto(base + "/test/fixtures/devices.html?strict&member#/settings/mydevices/nodes/local/settings")
  await memberPage.locator('[data-node-panel="settings"]').waitFor()
  await memberPage.locator('[data-node-upgrade="builtInUpdating"]').waitFor()
  assert.equal(await memberPage.locator('[data-node-upgrade-switch]').count(), 0, "member must not see switch-now button on Settings tab")
  await shot(memberPage, "local-version-member-draining.png")

  await memberPage.goto(base + "/test/fixtures/devices.html?strict&member#/settings/mydevices/nodes/local")
  await memberPage.locator('[data-node-action="upgradeRunning"]').waitFor()
  assert.equal(await memberPage.locator('[data-node-action-run="switchUpgradeNow"]').count(), 0, "member must not see switchUpgradeNow action")

  await memberPage.goto(base + "/test/fixtures/devices.html?strict&member#/settings/mydevices")
  await memberPage.locator('[data-attention-row="local:upgradeRunning"]').waitFor()
  assert.equal(await memberPage.locator('[data-attention-switch-local]').count(), 0, "member must not see overview switch-now button")
  await memberPage.close()

  // 4. Non-draining useNow(false) must NOT freeze timestamps at mount on OverviewTab
  localUpdating = null
  const clockBase = Date.now()
  offlineSince = clockBase - INITIAL_OFFLINE_MS
  const clockPage = await browser.newPage({ locale: "zh-CN", viewport: { width: 1360, height: 960 } })
  clockPage.setDefaultTimeout(12_000)
  await clockPage.addInitScript((baseMs) => {
    window.__nowShiftMs = 0
    Date.now = () => baseMs + window.__nowShiftMs
  }, clockBase)
  await wireRoutes(clockPage)

  await clockPage.goto(base + "/test/fixtures/devices.html?strict#/settings/mydevices")
  const offlineRow = clockPage.locator('[data-attention-row="n-offline:offline"]')
  await offlineRow.waitFor()
  const initialOfflineText = await offlineRow.innerText()
  assert.match(initialOfflineText, /1 分钟/, `expected initial ~1m offline duration, got: ${initialOfflineText}`)

  await clockPage.evaluate((delta) => { window.__nowShiftMs += delta }, CLOCK_SHIFT_MS)
  pollRev += 1
  await clockPage.evaluate(() => document.dispatchEvent(new Event("visibilitychange")))
  await clockPage.waitForFunction(() => {
    const el = document.querySelector('[data-attention-row="n-offline:offline"]')
    return el && /6 分钟/.test(el.textContent || "")
  })
  await clockPage.close()

  assert.deepEqual(errors, [])
  process.stdout.write("Local node drain: Version tab switch-now, owner/member gating, and non-frozen useNow(false) passed\n")
} finally {
  await browser.close()
}
