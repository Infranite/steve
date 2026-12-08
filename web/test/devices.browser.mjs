// The real devices pages with an isolated owner API. Run against Vite, with external Playwright.
import assert from "node:assert/strict"
import { mkdir } from "node:fs/promises"
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright")
const browser = await chromium.launch({ headless: true, ...(process.env.PLAYWRIGHT_EXECUTABLE ? { executablePath: process.env.PLAYWRIGHT_EXECUTABLE } : {}) })
const base = process.env.STEVE_TEST_WEB || "http://127.0.0.1:5198"
const page = await browser.newPage({ locale: "zh-CN", viewport: { width: 1360, height: 980 } })
const errors = [], writes = []
page.on("pageerror", e => errors.push(e.message))
const remote = { node_id: "fixture-remote", name: "Remote laptop", fingerprint: "9e3f5a07c21b84d60f9a77e3b10c4d52", state: "active", linked: true, local: false, max_sessions: 32, running: 32, waiting: 2, last_seen: Date.now() - 60_000,
  host: { os: "macos", os_version: "26.1", arch: "aarch64", cpus: 12, mem_total: 36 * 2 ** 30,
    file_access: {
      status: "missing",
      full_disk_access: "missing",
      locations: [{ location: "documents", status: "missing", path: "/Users/example/Documents" }],
      executable_path: "/Users/example/.steve-node/services/node-boot-runner",
    } },
  link: { route: "loopback", via: "tailcat", tls: false, since: 0, latency_ms: 38.2, latency_at: Date.now() },
  upgrade: { build: { version: "0.2.112", commit: "abc", target: "x" }, policy: "notify", own_policy: null, can: false, reason: "current", latest: null } }
const sample = {
  at: Date.now() - 20_000, sampled_at: Date.now() - 20_000, cpus: 12, load: [6, 5, 4], mem_total: 36 * 2 ** 30, mem_available: 18 * 2 ** 30, rtt_ms: 38,
  roots: [],
  volumes: [{
    volume_id: "disk3s5",
    name: "Macintosh Data",
    mount_point: "/mnt/data",
    free: 100 * 2 ** 30,
    total: 1858 * 2 ** 30,
    is_primary: true,
    locations: [
      { kind: "worktrees", path: "~/.steve/worktrees", count: 14, bytes: 195 * 2 ** 30 },
      { kind: "scratch", path: "~/.steve/scratch", count: 6, bytes: 215 * 2 ** 30, reclaimable_bytes: 180 * 2 ** 30 },
    ],
  }],
  sessions: 1,
  network: { rx_bytes_per_second: 1e6, tx_bytes_per_second: 64_000 },
  process: { cpu_seconds: 4, resident_bytes: 67_108_864, disk_written_bytes: 10_485_760 },
  adapter_disk_written_bytes: 52_428_800,
  session_vitals: [{ session_id: "ses_demo", cpu_seconds: 12.5, resident_bytes: 268_435_456, disk_written_bytes: 52_428_800 }],
}
const vitals = { "fixture-remote": { sampling: { interval_ms: 60_000, stale_after_ms: 180_000, now: Date.now() }, latest: sample, tokens: { per_minute: 130_000, today: 46_900_000, total_cost_usd: 42.5, today_cost_usd: 6.25 }, series: [{ at: Date.now() - 120_000, load: 0.4, mem: 0.5, rtt: 40 }, { at: Date.now() - 60_000, load: null, mem: 0.5, rtt: 38 }, { at: Date.now() - 20_000, load: 0.5, mem: 0.5, rtt: 38, network: sample.network }] } }
let nodes = [{ ...remote }, { ...remote }, { ...remote, node_id: "fixture-local", local: true }]
let status = 200, release, reads = 0
const held = new Promise(resolve => { release = resolve })
let hold = true, lastRateLimit = undefined
const json = (route, body, code = 200) => route.fulfill({ status: code, contentType: "application/json", body: JSON.stringify(body) })
await page.route("**/*", async route => {
  const request = route.request(), url = new URL(request.url())
  if (url.origin !== base) return route.abort("blockedbyclient")
  if (!url.pathname.startsWith("/api/")) return route.continue()
  if (request.method() !== "GET") writes.push(request.method() + " " + url.pathname)
  if (url.pathname === "/api/nodes/fixture-remote/limit" && request.method() === "POST") {
    const { max_sessions } = request.postDataJSON()
    assert.ok(Number.isInteger(max_sessions) && max_sessions >= 1 && max_sessions <= 256)
    nodes = nodes.map(n => n.node_id === remote.node_id ? { ...n, max_sessions } : n)
    return json(route, { ok: true })
  }
  if (url.pathname === "/api/nodes/fixture-remote/upgrade/switch" && request.method() === "POST") return json(route, { operation: "nup_fixture" }, 202)
  if (url.pathname === "/api/nodes/fixture-remote/upgrade/cancel" && request.method() === "POST") {
    nodes = nodes.map(n => n.node_id === remote.node_id
      ? {
          ...n,
          upgrade: {
            ...n.upgrade,
            can: true,
            reason: "outdated",
            transfer: null,
            latest: n.upgrade.latest ? { ...n.upgrade.latest, phase: "abandoned", cancelled_from: n.upgrade.latest.phase, updated: Date.now() } : null,
          },
        }
      : n)
    return json(route, { operation: "nup_fixture_stage" })
  }
  if (url.pathname === "/api/nodes/fixture-remote/upgrade/rate-limit" && request.method() === "PUT") {
    const { bytes_per_sec } = request.postDataJSON()
    assert.ok(bytes_per_sec === null || (Number.isInteger(bytes_per_sec) && bytes_per_sec >= 65_536 && bytes_per_sec <= 1_073_741_824))
    lastRateLimit = bytes_per_sec
    nodes = nodes.map(n => n.node_id === remote.node_id ? { ...n, upgrade: { ...n.upgrade, rate_limit_bps: bytes_per_sec } } : n)
    return json(route, { bytes_per_sec })
  }
  if (url.pathname === "/api/nodes/fixture-remote/upgrade" && request.method() === "POST") return json(route, { operation: "nup_retry" }, 202)
  if (url.pathname === "/api/nodes/fixture-remote/file-access" && request.method() === "POST") {
    const report = {
      status: "granted",
      full_disk_access: "granted",
      locations: [{ location: "documents", status: "granted", path: "/Users/example/Documents" }],
      executable_path: "/Users/example/.steve-node/services/node-boot-runner",
    }
    nodes = nodes.map(n => n.node_id === remote.node_id ? { ...n, host: { ...n.host, file_access: report } } : n)
    return json(route, report)
  }
  if (url.pathname === "/api/nodes/local/file-access" && request.method() === "POST") {
    const report = {
      status: "granted",
      full_disk_access: "granted",
      locations: [{ location: "documents", status: "granted", path: "/Users/example/Documents" }],
      executable_path: "/Users/example/.steve/current/bin/steve-hub",
    }
    nodes = nodes.map(n => n.local ? { ...n, host: { ...n.host, file_access: report } } : n)
    return json(route, report)
  }
  if (url.pathname === "/api/nodes/fixture-remote/pause" && request.method() === "POST") {
    nodes = nodes.map(n => n.node_id === remote.node_id ? { ...n, state: "paused" } : n)
    return json(route, { ok: true })
  }
  if (url.pathname === "/api/nodes") {
    reads++
    assert.equal(request.headers()["x-steve-ws"], "fixture-workspace")
    if (hold) await held
    return json(route, status === 200 ? { nodes } : { error: "fixture: node list unavailable" }, status)
  }
  if (url.pathname === "/api/vitals") return json(route, { nodes: vitals })
  if (url.pathname === "/api/node-harnesses") return json(route, { nodes: {} })
  if (url.pathname === "/api/nodes/maintenance-log") return json(route, { entries: [] })
  if (/^\/api\/nodes\/[^/]+\/dispatch$/.test(url.pathname)) return json(route, { node_id: url.pathname.split("/")[3], bots: [] })
  if (url.pathname.startsWith("/api/node-harness-updates/")) return json(route, { report: null, runs: {}, auto_failed: {}, retryable_unknown: [], auto_upgrade: { enabled: true, harnesses: {} }, at: Date.now(), error: null, code: null })
  if (url.pathname === "/api/nodes/upgrade-default") return json(route, { policy: "notify", hub: { version: "0.2.112", commit: "abc", target: "x" }, drain_secs: 1800, health_secs: 180 })
  if (url.pathname === "/api/node-context") return json(route, { owner_context: "off" })
  if (url.pathname === "/api/access") return json(route, { tokens: [], clients: [{ id: "c1", kind: "web", name: "This browser", platform: "macOS", version: "x", origin: null, created: 0, last_seen: Date.now(), last_route: "lan", last_ip: null, revoked: null }], current: "c1", route: "lan", hub: { version: "0.2.112" } })
  // OwnerChip's contacts probe and the device rows are deliberately not wired in this fixture.
  return json(route, {}, 404)
})
const row = () => page.locator('[data-node-row="fixture-remote"]')
/* the page reads again at once when it becomes visible, instead of waiting for its 10-second poll */
const reread = () => page.evaluate(() => document.dispatchEvent(new Event("visibilitychange")))
try {
  await page.goto(base + "/test/fixtures/devices.html?legacy#/settings/mydevices")
  await page.locator("[data-nodes]").waitFor()
  assert.equal(await page.locator("[data-node-row]").count(), 0, "loading is not an empty inventory")
  hold = false; release()
  await row().waitFor()
  assert.deepEqual(await page.locator("[data-node-row]").evaluateAll(xs => xs.map(x => x.getAttribute("data-node-row"))), ["local", "fixture-remote"], "the Hub's own Node first; duplicate identities are not extra Nodes")
  assert.equal(await page.getByText("Legacy duplicate", { exact: true }).count(), 0, "exact legacy identity is deduplicated")
  await row().locator("[data-node-status=queued]").getByText("排队 2", { exact: true }).waitFor()
  assert.equal(await page.getByText("全部在 Hub", { exact: true }).count(), 0)
  // 2-line NodeCard: sessions + CPU/Memory meters, plus bound Bots & 30d sessions on line 2
  await row().locator('[data-node-agents="32"]').waitFor()
  await row().locator('[data-metric="cpu"]').getByText("50%", { exact: true }).waitFor()
  await row().locator('[data-metric="memory"]').getByText("50%", { exact: true }).waitFor()
  await row().locator('[data-node-bound-bots="0"]').waitFor()
  await row().locator('[data-node-sessions-30d="0"]').waitFor()
  assert.equal(await row().locator('[data-metric="network"], [data-metric="tokens"], [data-metric="rtt"], [data-node-host]').count(), 0)
  assert.equal(await row().locator("[data-node-alert]").count(), 0, "a Node with nothing to do shows no alert line")

  await row().click()
  await page.waitForFunction(() => location.hash === "#/settings/mydevices/nodes/fixture-remote")
  const detail = page.locator("[data-node-detail]")
  await page.locator("[data-node-sub]").getByText("经 tailcat 连到 Hub", { exact: true }).waitFor()
  assert.equal(await detail.locator("[data-running]").getAttribute("data-running"), "32")
  assert.equal(await detail.locator("[data-running]").getAttribute("data-waiting"), "2")
  assert.match((await detail.locator('[data-vital="disk-written"]').innerText()).replace(/\s+/g, " "), /磁盘写入 60 MB/)
  assert.match((await detail.locator('[data-vital="cost"]').innerText()).replace(/\s+/g, " "), /累计费用 \$42\.50 · 今日 \$6\.25/)
  await detail.locator('[data-node-action="fileAccess"]').waitFor()
  // Overview holds 24h trends, resources, volume-grouped disks, and per-session resource table
  await detail.locator("[data-node-trends]").waitFor()
  assert.equal(await detail.locator("[data-resource-disks] [data-disk-volume]").count(), 1, "multiple locations on the same physical volume collapse into one volume row")
  const volRow = detail.locator('[data-disk-volume="disk3s5"]')
  await volRow.getByText("Macintosh Data", { exact: true }).waitFor()
  await volRow.locator("[data-volume-locations] summary").click()
  await volRow.locator('[data-volume-location="worktrees"]').getByText(/事项工作树 14 个.*共 195 GB/).waitFor()
  await volRow.locator('[data-volume-location="scratch"]').getByText(/临时目录 6 个.*可回收 180 GB/).waitFor()
  assert.match((await detail.locator('[data-resource="disk-written"]').innerText()).replace(/\s+/g, " "), /60 MB.*进程 10 MB · 活跃会话 50 MB/)
  assert.match((await detail.locator('[data-resource="cost"]').innerText()).replace(/\s+/g, " "), /\$42\.50.*今日 \$6\.25/)
  const svRow = detail.locator('[data-node-session-vitals] [data-node-session-vital="ses_demo"]')
  await svRow.waitFor()
  assert.match((await svRow.innerText()).replace(/\s+/g, " "), /ses_demo 12\.5 s 256 MB 50 MB/)

  // Settings tab holds identity & fingerprint, upgrade, personal config, file access & capacity limit
  await detail.locator('[data-node-tab="settings"]').click()
  await detail.locator(`[data-node-fingerprint="${remote.fingerprint}"]`).getByText("9e3f 5a07 c21b 84d6 0f9a 77e3 b10c 4d52", { exact: true }).waitFor()
  await detail.getByText("最近连接", { exact: true }).waitFor()
  assert.equal(await detail.getByText("Hub-only harness", { exact: true }).count(), 0)
  assert.equal(await detail.locator("[data-owner-chip]").count(), 0)
  await detail.locator('[data-node-upgrade="current"]').getByText("与 Hub 一致", { exact: true }).waitFor()
  await detail.locator('[data-node-owner-context="inherit"]').getByText("跟随 Hub 默认（不加载）", { exact: true }).waitFor()
  assert.deepEqual(writes, [], "inventory and identity inspection never mutate pairing or permissions")
  const fileAccess = detail.locator('[data-node-file-access="missing"]')
  await fileAccess.locator('[data-file-access-location="documents"]').getByText("文稿", { exact: true }).waitFor()
  await fileAccess.locator('[data-file-access-location="documents"]').getByText("需要授权", { exact: true }).waitFor()
  await fileAccess.getByText("steve node file-access", { exact: true }).waitFor()
  await fileAccess.locator("[data-node-file-access-recheck]").click()
  await detail.locator('[data-node-file-access="granted"] [data-file-access-location="documents"]').getByText("已确认可访问", { exact: true }).waitFor()
  assert.deepEqual(writes, ["POST /api/nodes/fixture-remote/file-access"])
  // Capacity changes are explicit saves, not new pairing or execution approvals.
  const capacity = detail.locator("[data-session-limit-input]")
  assert.equal(await capacity.getAttribute("aria-valuenow"), "32")
  /* what a change does is in the tip beside the limit's name: it opens on a click (a tap on a phone), not only on hover,
   * closes on Escape and opens and closes again from its button */
  const how = detail.locator("[data-limit-how]")
  await how.click()
  assert.match(await page.locator("[data-limit-semantics]").textContent(), /无需重启.*不打断/)
  assert.equal(await how.getAttribute("aria-expanded"), "true")
  await page.keyboard.press("Escape")
  await page.locator("[data-limit-semantics]").waitFor({ state: "detached" })
  await how.click(); await page.locator("[data-limit-semantics]").waitFor()
  await how.click(); await page.locator("[data-limit-semantics]").waitFor({ state: "detached" })
  await capacity.fill("64"); await capacity.blur()
  assert.deepEqual(writes, ["POST /api/nodes/fixture-remote/file-access"], "editing a capacity does not save until requested")
  await detail.locator("[data-session-limit-save]").click()
  await detail.locator('[data-session-limit="64"]').waitFor()
  assert.deepEqual(writes, ["POST /api/nodes/fixture-remote/file-access", "POST /api/nodes/fixture-remote/limit"])
  await detail.locator('[data-node-tab="overview"]').click()
  for (const width of [1440, 390]) {
    for (const dark of [false, true]) {
      await page.setViewportSize({ width, height: 980 })
      await page.evaluate(dark => document.documentElement.classList.toggle("dark", dark), dark)
      assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), "the Node's page does not overflow")
      if (process.env.STEVE_TEST_SHOTS) { await mkdir(process.env.STEVE_TEST_SHOTS, { recursive: true }); await page.screenshot({ path: `${process.env.STEVE_TEST_SHOTS}/node-${width}-${dark ? "dark" : "light"}.png`, fullPage: true, animations: "disabled" }) }
    }
  }
  await page.setViewportSize({ width: 1360, height: 980 }); await page.evaluate(() => document.documentElement.classList.remove("dark"))
  // an upgrade waiting for running sessions: "switch now" asks that upgrade to stop waiting, never starts a second one
  const draining = { operation_id: "nup_fixture", version: "0.2.113", from_version: "0.2.112", phase: "draining", error: null, requested_by: "owner", force: false, created: Date.now() - 60_000, updated: Date.now() - 10_000 }
  nodes = nodes.map(n => n.node_id === remote.node_id ? { ...n, upgrade: { ...n.upgrade, can: false, reason: "busy", latest: draining } } : n)
  await detail.locator('[data-node-tab="settings"]').click()
  await reread()
  await detail.locator('[data-node-upgrade="running"] [data-upgrade-drain]').waitFor()
  await detail.locator("[data-node-upgrade-switch]").getByText("立即切换（中断 32 个会话）", { exact: true }).click()
  for (let i = 0; i < 100 && writes.at(-1) !== "POST /api/nodes/fixture-remote/upgrade/switch"; i++) await page.waitForTimeout(50)
  assert.deepEqual(writes.slice(-1), ["POST /api/nodes/fixture-remote/upgrade/switch"])
  assert.ok(!writes.includes("POST /api/nodes/fixture-remote/upgrade"), "switch now does not start another upgrade")

  // Per-Node upgrade download speed limit: preset and custom KB/s input
  await detail.locator('[data-select="node-upgrade-rate-limit-select"]').click()
  await page.getByRole("option", { name: "1.0 MB/s", exact: true }).click()
  for (let i = 0; i < 100 && writes.at(-1) !== "PUT /api/nodes/fixture-remote/upgrade/rate-limit"; i++) await page.waitForTimeout(50)
  assert.equal(lastRateLimit, 1024 * 1024)
  await detail.locator('[data-node-upgrade-rate-limit="1048576"]').waitFor()

  await detail.locator('[data-select="node-upgrade-rate-limit-select"]').click()
  await page.getByRole("option", { name: "自定义…", exact: true }).click()
  const rateInput = detail.locator("[data-node-upgrade-rate-limit-input]")
  await rateInput.fill("768"); await rateInput.blur()
  const writeCountBeforeCustom = writes.length
  await detail.locator("[data-node-upgrade-rate-limit-save]").click()
  for (let i = 0; i < 100 && writes.length === writeCountBeforeCustom; i++) await page.waitForTimeout(50)
  assert.equal(writes.at(-1), "PUT /api/nodes/fixture-remote/upgrade/rate-limit")
  assert.equal(lastRateLimit, 768 * 1024)
  await detail.locator('[data-node-upgrade-rate-limit="786432"]').waitFor()

  // Staging upgrade with rate cap shows cap badge and supports explicit owner cancellation
  const staging = { operation_id: "nup_fixture_stage", version: "0.2.112", from_version: "0.2.111", phase: "staging", error: null, requested_by: "owner", force: false, created: Date.now() - 30_000, updated: Date.now() - 1000 }
  const stageTransfer = { done: 41.2 * 1048576, total: 93 * 1048576, rate: 512 * 1024, last_byte_at: Date.now() - 1000, path: "http", restarts: 0 }
  nodes = nodes.map(n => n.node_id === remote.node_id ? { ...n, node_version: "0.2.111", upgrade: { ...n.upgrade, rate_limit_bps: 768 * 1024, can: false, reason: "busy", transfer: stageTransfer, latest: staging } } : n)
  await reread()
  await detail.locator('[data-node-upgrade="running"] [data-upgrade-transfer-cap]').getByText(/限速 768 KB\/s/).waitFor()
  await detail.locator("[data-node-upgrade-cancel]").click()
  for (let i = 0; i < 100 && writes.at(-1) !== "POST /api/nodes/fixture-remote/upgrade/cancel"; i++) await page.waitForTimeout(50)
  assert.equal(writes.at(-1), "POST /api/nodes/fixture-remote/upgrade/cancel")
  await detail.locator('[data-node-upgrade="outdated"] [data-upgrade-cancelled-hint="resume"]').waitFor()
  await detail.locator('[data-node-upgrade-start][data-node-upgrade-retry="true"]').waitFor()

  // Cancelled during draining must NOT show resume wording.
  nodes = nodes.map(n => n.node_id === remote.node_id ? {
    ...n,
    node_version: "0.2.111",
    upgrade: { ...n.upgrade, can: true, reason: "outdated", transfer: null, latest: { ...staging, phase: "abandoned", cancelled_from: "draining", updated: Date.now() } },
  } : n)
  await reread()
  const plainCancelHint = await detail.locator('[data-node-upgrade="outdated"] [data-upgrade-cancelled-hint="plain"]').textContent()
  assert.ok(plainCancelHint && !/接着下|resume/i.test(plainCancelHint), `unexpected resume wording: ${plainCancelHint}`)

  // Failed unpack must NOT show resume hint.
  nodes = nodes.map(n => n.node_id === remote.node_id ? {
    ...n,
    node_version: "0.2.111",
    upgrade: {
      ...n.upgrade,
      can: true,
      reason: "outdated",
      transfer: null,
      latest: {
        operation_id: "nup_fixture_unpack_fail",
        version: "0.2.112",
        from_version: "0.2.111",
        phase: "failed",
        error: "unpack failed",
        failure: { step: "staging", code: "unpack_failed", switched: false },
        requested_by: "owner",
        force: false,
        created: Date.now() - 60_000,
        updated: Date.now() - 10_000,
      },
    },
  } : n)
  await reread()
  await detail.locator('[data-node-upgrade="failed"]').waitFor()
  assert.equal(await detail.locator('[data-node-upgrade="failed"] [data-upgrade-resume-hint]').count(), 0)

  // Switching phase cannot be cancelled; failed staging transfer displays auto-retry & resume hints and supports explicit Retry
  nodes = nodes.map(n => n.node_id === remote.node_id ? { ...n, node_version: "0.2.111", upgrade: { ...n.upgrade, can: false, reason: "busy", transfer: null, latest: { ...staging, phase: "switching" } } } : n)
  await reread()
  await detail.locator('[data-node-upgrade="running"]').waitFor()
  assert.equal(await detail.locator("[data-node-upgrade-cancel]").count(), 0)

  const failedStaging = {
    operation_id: "nup_fixture_fail",
    version: "0.2.112",
    from_version: "0.2.111",
    phase: "failed",
    error: "served 41.2 MB of 93.0 MB via HTTP; no new progress for 10 min",
    failure: { step: "staging", code: "stage_stall", switched: false, path: "http", done: 41.2 * 1048576, total: 93 * 1048576, duration_ms: 600_000 },
    requested_by: "hub",
    force: false,
    created: Date.now() - 620_000,
    updated: Date.now() - 10_000,
  }
  nodes = nodes.map(n => n.node_id === remote.node_id ? {
    ...n,
    node_version: "0.2.111",
    upgrade: {
      ...n.upgrade,
      policy: "auto",
      rate_limit_bps: 768 * 1024,
      auto_retry: { attempts: 1, max_attempts: 3, will_retry: true },
      can: true,
      reason: "outdated",
      transfer: null,
      latest: failedStaging,
    },
  } : n)
  await reread()
  await detail.locator('[data-node-upgrade="failed"] [data-upgrade-retry-hint]').getByText(/第 2\/3 次尝试/).waitFor()
  await detail.locator('[data-node-upgrade="failed"] [data-upgrade-resume-hint]').waitFor()
  await detail.locator('[data-node-upgrade-start][data-node-upgrade-retry="true"]').click()
  for (let i = 0; i < 100 && writes.at(-1) !== "POST /api/nodes/fixture-remote/upgrade"; i++) await page.waitForTimeout(50)
  assert.equal(writes.at(-1), "POST /api/nodes/fixture-remote/upgrade")

  // Clear custom rate limit back to unlimited and restore original node state
  const writeCountBeforeClear = writes.length
  await detail.locator('[data-select="node-upgrade-rate-limit-select"]').click()
  await page.getByRole("option", { name: "不限速", exact: true }).click()
  for (let i = 0; i < 100 && writes.length === writeCountBeforeClear; i++) await page.waitForTimeout(50)
  assert.equal(lastRateLimit, null)

  nodes = nodes.map(n => n.node_id === remote.node_id ? { ...n, node_version: undefined, upgrade: remote.upgrade } : n)
  await reread()
  await detail.locator('[data-node-upgrade="current"]').waitFor()
  await page.locator("[data-node-pause=active]").click()
  await page.locator("[data-node-pause=paused]").waitFor()
  assert.deepEqual(writes.slice(-1), ["POST /api/nodes/fixture-remote/pause"], "stopping new work is the owner's explicit action")
  await page.locator("[data-back]").click()
  await page.waitForFunction(() => location.hash === "#/settings/mydevices")
  await row().locator("[data-node-status=paused]").getByText("已暂停接收", { exact: true }).waitFor()

  // Local macOS Node shows the same real FileAccessReport and recheck path instead of skipping with localNote
  await page.locator('[data-node-row="local"]').click()
  await page.waitForFunction(() => location.hash === "#/settings/mydevices/nodes/local")
  const localDetail = page.locator("[data-node-detail]")
  await localDetail.locator('[data-node-action="fileAccess"]').waitFor()
  await localDetail.locator('[data-node-tab="settings"]').click()
  const localAccess = localDetail.locator('[data-node-file-access="missing"]')
  await localAccess.locator('[data-file-access-location="documents"]').getByText("/Users/example/Documents", { exact: true }).waitFor()
  await localAccess.locator("[data-file-access-executable]").getByText("/Users/example/.steve-node/services/node-boot-runner", { exact: true }).waitFor()
  await localAccess.getByText("steve hub file-access", { exact: true }).waitFor()
  await localAccess.locator("[data-node-file-access-recheck]").click()
  await localDetail.locator('[data-node-file-access="granted"] [data-file-access-location="documents"]').getByText("已确认可访问", { exact: true }).waitFor()
  assert.deepEqual(writes.slice(-1), ["POST /api/nodes/local/file-access"])
  await page.locator("[data-back]").click()
  await page.waitForFunction(() => location.hash === "#/settings/mydevices")

  for (const [change, kind, words] of [[{ state: "active", linked: false }, "offline", "离线 · 1 分钟前"], [{ state: "pending" }, "pending", "待确认指纹"], [{ state: "active", waiting: 0, linked: true }, "online", "在线"]]) {
    nodes = nodes.map(n => n.node_id === remote.node_id ? { ...n, ...change } : n)
    await reread()
    await row().locator(`[data-node-status=${kind}]`).getByText(words, { exact: true }).waitFor()
  }
  nodes = nodes.map(n => n.node_id === remote.node_id ? { ...n, state: "revoked" } : n)
  await reread()
  await page.locator("[data-nodes-revoked] summary").getByText("已撤销配对 · 1", { exact: true }).waitFor()
  status = 503
  await reread()
  await page.locator("[data-node-error]").waitFor()
  assert.equal(await page.locator("[data-node-row=local]").count(), 1, "a failed read keeps what was read last")
  status = 200; nodes = [{ ...remote }, { ...remote, node_id: "fixture-local", local: true }]
  const beforePoll = reads
  await page.locator("[data-node-error]").waitFor({ state: "detached", timeout: 13_000 })
  assert.ok(reads > beforePoll, "visible inventory refreshes without a page reload")

  await page.goto(base + "/test/fixtures/devices.html#/settings/mydevices")
  await page.locator('[data-attention-row="offline"], [data-node-row]').first().waitFor()
  nodes = nodes.map(n => n.node_id === remote.node_id ? { ...n, linked: false, offline: {
    reason: "unreachable", since: Date.now() - 3 * 3_600_000, duration_ms: 3 * 3_600_000,
  } } : n)
  await reread()
  const attention = page.locator('[data-attention-row="fixture-remote:offline"]')
  await attention.getByText(/已离线 3 小时/).waitFor()
  await attention.getByText(/Hub 未收到在线连接/).waitFor()
  await attention.locator("[data-attention-open]").click()
  await page.locator('[data-node-offline-reason="unreachable"]').getByText(/Hub 未收到在线连接/).waitFor()
  await page.locator('[data-tab-action="offline"]').getByText(/已离线 3 小时/).waitFor()
  await page.setViewportSize({ width: 390, height: 844 })
  assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), "mobile has no horizontal overflow")
  if (process.env.STEVE_TEST_SHOTS) await page.screenshot({ path: process.env.STEVE_TEST_SHOTS + "/devices-mobile.png", fullPage: true, animations: "disabled" })
  assert.deepEqual(errors, [])
  process.stdout.write("Devices: Node list, one status per Node, loading/failure, refresh, deduplication, the Node's page, its limit and pause, overview and mobile passed\n")
} finally { await browser.close() }
