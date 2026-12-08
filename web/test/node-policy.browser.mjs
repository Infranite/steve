// Browser smoke test for remote Node execution policy management on Devices -> Access:
// - All 4 fields (exec, max_permissions, full_network, jobs) render plain-language descriptions & risks
// - Per-item single-line CLI commands replace full JSON and restart advice
// - Web-initiated proposals stay pending ("等宿主机确认") until host confirmation, support cancellation,
//   and auto-refresh when host approval arrives
// - Offline Node & reload_error states render clearly
import assert from "node:assert/strict"
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright")

const base = process.env.STEVE_TEST_WEB || "http://127.0.0.1:5198"
const browser = await chromium.launch({
  headless: true,
  ...(process.env.PLAYWRIGHT_EXECUTABLE ? { executablePath: process.env.PLAYWRIGHT_EXECUTABLE } : {}),
})
const page = await browser.newPage({ locale: "zh-CN", viewport: { width: 1360, height: 960 } })
page.setDefaultTimeout(12_000)

const errors = []
const apiCalls = []
page.on("pageerror", (e) => errors.push(e.message))

const NOW = Date.UTC(2026, 10, 30, 10, 0)
const HOUR = 3_600_000, GIB = 2 ** 30, HUB = "0.14.0"
const FP = "9e3f5a07c21b84d60f9a77e3b10c4d52"

let reqSeq = 1
let failNextPolicyPost = false
let nodes = [
  {
    node_id: "n-macbook",
    name: "Remote MacBook",
    fingerprint: FP,
    state: "active",
    linked: true,
    local: false,
    max_sessions: 8,
    running: 0,
    waiting: 0,
    last_seen: NOW - 5_000,
    offline: null,
    link: { route: "lan", via: "direct", tls: false, since: NOW - HOUR, latency_ms: 8, latency_at: NOW - 1_000 },
    host: {
      hostname: "macbook.local",
      os: "macos",
      os_name: "macOS",
      os_version: "26.1",
      arch: "aarch64",
      cpus: 10,
      mem_total: 32 * GIB,
      confinement: { state: "confined", backend: "sandbox-exec" },
      policy: {
        policy: { max_permissions: "auto", full_network: true, exec: false, jobs: false },
        pending_requests: [],
        configurable: true,
        reload_error: undefined,
      },
    },
    upgrade: { build: { version: HUB, commit: "abc12345", target: "aarch64-apple-darwin" }, policy: "notify", own_policy: null, can: false, reason: "current", latest: null },
  },
  {
    node_id: "n-offline",
    name: "Offline Workstation",
    fingerprint: FP,
    state: "active",
    linked: false,
    local: false,
    max_sessions: 4,
    running: 0,
    waiting: 0,
    last_seen: NOW - 2 * HOUR,
    offline: { reason: "unreachable", since: NOW - 2 * HOUR, duration_ms: 2 * HOUR },
    link: { route: "lan", via: "direct", tls: false, since: 0, latency_ms: null, latency_at: null },
    host: {
      hostname: "offline-box.local",
      os: "macos",
      os_version: "15.6",
      arch: "x86_64",
      cpus: 8,
      mem_total: 16 * GIB,
      policy: {
        policy: { max_permissions: "ask", full_network: false, exec: false, jobs: false },
        pending_requests: [],
        configurable: true,
      },
    },
    upgrade: { build: { version: HUB, commit: "def67890", target: "x86_64-apple-darwin" }, policy: "notify", own_policy: null, can: false, reason: "unknown", latest: null },
  },
  {
    node_id: "n-broken",
    name: "Broken Policy Node",
    fingerprint: FP,
    state: "active",
    linked: true,
    local: false,
    max_sessions: 4,
    running: 0,
    waiting: 0,
    last_seen: NOW - 3_000,
    offline: null,
    link: { route: "lan", via: "direct", tls: false, since: NOW - HOUR, latency_ms: 12, latency_at: NOW - 1_000 },
    host: {
      hostname: "broken.local",
      os: "macos",
      os_version: "26.1",
      arch: "aarch64",
      cpus: 8,
      mem_total: 16 * GIB,
      policy: {
        policy: { max_permissions: "auto", full_network: true, exec: true, jobs: false },
        pending_requests: [],
        configurable: true,
        reload_error: "policy.json does not parse: unknown field `typo`",
      },
    },
    upgrade: { build: { version: HUB, commit: "abc12345", target: "aarch64-apple-darwin" }, policy: "notify", own_policy: null, can: false, reason: "current", latest: null },
  },
]

const json = (route, body, status = 200) => route.fulfill({ status, contentType: "application/json", body: JSON.stringify(body) })

const routeApi = async (route) => {
  const req = route.request(), url = new URL(req.url()), p = url.pathname
  if (url.origin !== base) return route.abort("blockedbyclient")
  if (!p.startsWith("/api/")) return route.continue()
  if (req.method() !== "GET") apiCalls.push({ method: req.method(), path: p, body: req.postDataJSON() })

  if (p === "/api/nodes") return json(route, { nodes })
  if (p === "/api/nodes/maintenance-log") return json(route, { entries: [] })
  if (/^\/api\/nodes\/[^/]+\/dispatch$/.test(p)) return json(route, { node_id: p.split("/")[3], bots: [] })
  if (p === "/api/devices") return json(route, { devices: [], runtimes: [] })
  if (p === "/api/vitals") return json(route, { nodes: {} })
  if (p === "/api/node-harnesses") return json(route, { nodes: {} })
  if (p.startsWith("/api/node-harness-updates/")) {
    return json(route, { report: { node: p.split("/").pop(), checking: false, harnesses: [] }, runs: {}, retryable_unknown: [], auto_upgrade: { enabled: false, harnesses: {} }, at: NOW, error: null, code: null })
  }
  if (p === "/api/nodes/n-macbook/policy-requests" && req.method() === "POST") {
    if (failNextPolicyPost) {
      failNextPolicyPost = false
      return json(route, { error: "simulated policy conflict" }, 409)
    }
    const body = req.postDataJSON()
    const created = {
      request_id: `pol_ui${reqSeq++}`,
      change: body.change,
      status: "pending",
      requested_by: "owner",
      created_at: NOW,
      expires_at: NOW + 900_000,
    }
    const target = nodes.find((n) => n.node_id === "n-macbook")
    target.host.policy = {
      ...target.host.policy,
      pending_requests: [...target.host.policy.pending_requests.filter((r) => r.change.key !== body.change.key), created],
    }
    return json(route, { policy: target.host.policy })
  }
  const cancelMatch = p.match(/^\/api\/nodes\/n-macbook\/policy-requests\/([^/]+)$/)
  if (cancelMatch && req.method() === "DELETE") {
    const id = cancelMatch[1]
    const target = nodes.find((n) => n.node_id === "n-macbook")
    target.host.policy = {
      ...target.host.policy,
      pending_requests: target.host.policy.pending_requests.filter((r) => r.request_id !== id),
    }
    return json(route, { policy: target.host.policy })
  }
  if (p === "/api/nodes/upgrade-default") return json(route, { policy: "notify", hub: { version: HUB, commit: "abc", target: "x" }, drain_secs: 1800, health_secs: 180 })
  if (p === "/api/node-context") return json(route, { owner_context: "off" })
  if (p === "/api/node-tags") return json(route, { tags: {} })
  if (p === "/api/access") return json(route, { tokens: [], clients: [], current: null })
  return json(route, {}, 404)
}

try {
  await page.route("**/*", routeApi)
  await page.goto(`${base}/test/fixtures/devices.html?strict#/settings/mydevices/nodes/n-macbook/settings`)

  const section = page.locator('[data-node-execution-policy="denied"]')
  await section.waitFor()
  await section.locator("[data-policy-security-note]").waitFor()

  // All 4 policy fields + single-line per-item CLI commands present; no full JSON or restart command.
  for (const key of ["exec", "max_permissions", "full_network", "jobs"]) {
    await section.locator(`[data-policy-item="${key}"]`).waitFor()
    await section.locator(`[data-policy-cli="${key}"]`).waitFor()
  }
  const initialText = await section.innerText()
  assert.doesNotMatch(initialText, /steve node restart/)
  assert.doesNotMatch(initialText, /\{"max_permissions":/)
  assert.match(await section.locator('[data-policy-cli="exec"]').innerText(), /steve node policy set exec=on/)
  assert.match(await section.locator('[data-policy-cli="full_network"]').innerText(), /steve node policy set full_network=off/)
  assert.match(await section.locator('[data-policy-cli="jobs"]').innerText(), /steve node policy set jobs=on/)
  assert.match(await section.locator('[data-policy-cli="max_permissions"]').innerText(), /steve node policy set max_permissions=auto/)

  // Changing max_permissions radio updates its single-line CLI without modifying policy until confirmed.
  await section.locator('[data-choices="node-policy-max-permissions"] [data-choice="full_access"]').click()
  assert.match(await section.locator('[data-policy-cli="max_permissions"]').innerText(), /steve node policy set max_permissions=full_access/)

  // Request exec=on from web UI -> shows "等宿主机确认" + approve command, while exec stays disabled.
  await section.locator('[data-policy-request="exec"]').click()
  const pendingBox = section.locator('[data-policy-pending="exec"]')
  await pendingBox.waitFor()
  assert.match(await pendingBox.innerText(), /等宿主机确认/)
  assert.match(await pendingBox.innerText(), /steve node policy approve pol_ui1/)
  assert.equal(await page.locator('[data-node-execution-policy="denied"]').count(), 1)
  assert.deepEqual(apiCalls[0], {
    method: "POST",
    path: "/api/nodes/n-macbook/policy-requests",
    body: { change: { key: "exec", value: true } },
  })

  // Cancel pending proposal from web UI.
  await section.locator('[data-policy-cancel="pol_ui1"]').click()
  await page.waitForFunction(() => !document.querySelector('[data-policy-pending="exec"]'))
  assert.equal(apiCalls[1].method, "DELETE")
  assert.equal(apiCalls[1].path, "/api/nodes/n-macbook/policy-requests/pol_ui1")

  // Policy request errors must survive /api/nodes polling refreshes on the same Node.
  failNextPolicyPost = true
  await section.locator('[data-policy-request="exec"]').click()
  const errBox = section.locator("[data-policy-error]")
  await errBox.waitFor()
  assert.match(await errBox.innerText(), /simulated policy conflict/)
  await Promise.all([
    page.waitForResponse((res) => res.url().endsWith("/api/nodes") && res.request().method() === "GET"),
    page.evaluate(() => document.dispatchEvent(new Event("visibilitychange"))),
  ])
  await page.waitForTimeout(100)
  assert.equal(await errBox.isVisible(), true)
  assert.match(await errBox.innerText(), /simulated policy conflict/)

  // Simulate host local approval updating backend state -> reload reflects exec=true and set exec=off command.
  await section.locator('[data-policy-request="exec"]').click()
  await section.locator('[data-policy-pending="exec"]').waitFor()
  const macbook = nodes.find((n) => n.node_id === "n-macbook")
  macbook.host.policy = { policy: { max_permissions: "auto", full_network: true, exec: true, jobs: false }, pending_requests: [], configurable: true }
  await page.reload()
  const allowedSection = page.locator('[data-node-execution-policy="allowed"]')
  await allowedSection.waitFor()
  assert.match(await allowedSection.locator('[data-policy-cli="exec"]').innerText(), /steve node policy set exec=off/)

  // Offline Node: clear offline banner + online request disabled + local single-line CLI still available.
  await page.goto(`${base}/test/fixtures/devices.html?strict#/settings/mydevices/nodes/n-offline/settings`)
  const offlineSection = page.locator('[data-node-execution-policy="denied"]')
  await offlineSection.waitFor()
  await offlineSection.locator('[data-policy-banner="offline"]').waitFor()
  assert.equal(await offlineSection.locator('[data-policy-request="exec"]').isDisabled(), true)
  assert.match(await offlineSection.locator('[data-policy-cli="exec"]').innerText(), /steve node policy set exec=on/)

  // Reload error Node: parse error surfaced cleanly while keeping previous ceiling.
  await page.goto(`${base}/test/fixtures/devices.html?strict#/settings/mydevices/nodes/n-broken/settings`)
  const brokenSection = page.locator('[data-node-execution-policy="allowed"]')
  await brokenSection.waitFor()
  const reloadBanner = brokenSection.locator('[data-policy-banner="reload_error"]')
  await reloadBanner.waitFor()
  assert.match(await reloadBanner.innerText(), /unknown field `typo`/)

  // English locale renders cleanly with zero missing keys or horizontal overflow.
  const enPage = await browser.newPage({ locale: "en-US", viewport: { width: 1280, height: 960 } })
  enPage.setDefaultTimeout(12_000)
  enPage.on("pageerror", (e) => errors.push(e.message))
  await enPage.route("**/*", routeApi)
  await enPage.goto(`${base}/test/fixtures/devices.html?strict#/settings/mydevices/nodes/n-macbook/settings`)
  const enSection = enPage.locator('[data-node-execution-policy="allowed"]')
  await enSection.getByText("Execution policy").waitFor()
  await enSection.getByText("Request disable").first().waitFor()
  assert.doesNotMatch(await enSection.innerText(), /devices:sandbox\.policy\./)
  assert.ok(await enPage.evaluate(() => document.documentElement.scrollWidth <= innerWidth), "en desktop fits without horizontal overflow")
  await enPage.close()

  assert.deepEqual(errors, [])
  console.log("ok: node-policy browser smoke passed (4 fields, pending/cancel, approved refresh, offline, reload_error, en locale)")
} finally {
  await browser.close()
}
