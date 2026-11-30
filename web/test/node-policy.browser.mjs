// Browser smoke test for remote Node execution policy management on Devices -> Access:
// - All 4 fields (exec, max_permissions, full_network, jobs) render plain-language descriptions & risks
// - Safe-direction tightening applies immediately without passkey or host confirmation
// - Host-confirmed passkey enrollment queues pke_* -> after host approval unlocks Node-verified passkey relaxation
// - Plain-language confirmation modal explains exact change, risks, compromised-Hub residual risk, and keeps host-confirm fallback
// - Passkey revocation immediately removes key and updates Maintenance & audit log ("维护与自动记录")
// - Offline Node & reload_error states render clearly in zh-CN and en-US with zero horizontal overflow
import assert from "node:assert/strict"
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright")

const base = process.env.STEVE_TEST_WEB || "http://127.0.0.1:5198"
const baseUrl = new URL(base)
const baseOrigin = baseUrl.origin
const baseHost = baseUrl.hostname

const browser = await chromium.launch({
  headless: true,
  ...(process.env.PLAYWRIGHT_EXECUTABLE ? { executablePath: process.env.PLAYWRIGHT_EXECUTABLE } : {}),
})

async function installWebAuthnMock(targetPage) {
  await targetPage.addInitScript(() => {
    window.__webauthnCalls = []
    if (!window.PublicKeyCredential) {
      window.PublicKeyCredential = function PublicKeyCredential() {}
    }
    const enc = (str) => new TextEncoder().encode(str).buffer
    Object.defineProperty(navigator, "credentials", {
      configurable: true,
      value: {
        create: async (opts) => {
          window.__webauthnCalls.push({ kind: "create", origin: location.origin, rpId: opts?.publicKey?.rp?.id })
          return {
            id: "Y3JlZF9tYWNib29r",
            rawId: enc("cred_macbook"),
            type: "public-key",
            getClientExtensionResults: () => ({}),
            response: {
              attestationObject: enc("att_obj"),
              clientDataJSON: enc(JSON.stringify({ type: "webauthn.create", origin: location.origin })),
              getTransports: () => ["internal"],
            },
          }
        },
        get: async (opts) => {
          window.__webauthnCalls.push({ kind: "get", origin: location.origin, rpId: opts?.publicKey?.rpId })
          return {
            id: "Y3JlZF9tYWNib29r",
            rawId: enc("cred_macbook"),
            type: "public-key",
            getClientExtensionResults: () => ({}),
            response: {
              authenticatorData: enc("auth_data"),
              clientDataJSON: enc(JSON.stringify({ type: "webauthn.get", origin: location.origin })),
              signature: enc("sig_valid"),
              userHandle: enc("owner"),
            },
          }
        },
      },
    })
  })
}

const page = await browser.newPage({ locale: "zh-CN", viewport: { width: 1360, height: 960 } })
page.setDefaultTimeout(12_000)
await installWebAuthnMock(page)

const errors = []
const apiCalls = []
page.on("pageerror", (e) => errors.push(e.message))

const NOW = Date.UTC(2026, 10, 30, 10, 0)
const HOUR = 3_600_000, GIB = 2 ** 30, HUB = "0.14.0"
const FP = "9e3f5a07c21b84d60f9a77e3b10c4d52"

let reqSeq = 1
let auditSeq = 1
let pendingEnrollLabel = "Owner MacBook Touch ID"
const maintenanceLogs = {
  "n-macbook": [],
  "n-offline": [],
  "n-broken": [],
}

function recordAudit(nodeId, entry) {
  const full = { id: `pa_ui${auditSeq++}`, at: NOW + auditSeq * 1000, ...entry }
  const target = nodes.find((n) => n.node_id === nodeId)
  if (target?.host?.policy) {
    target.host.policy = {
      ...target.host.policy,
      recent_audit: [full, ...(target.host.policy.recent_audit ?? [])],
    }
  }
  maintenanceLogs[nodeId] = [
    {
      id: full.id,
      at: full.at,
      what: `policy_${full.action}`,
      actor: full.actor ?? "u1",
      actor_name: "Owner",
      policy: full,
    },
    ...(maintenanceLogs[nodeId] ?? []),
  ]
}

function applyPolicyChange(policyObj, change) {
  const next = { ...policyObj }
  if (change.key === "max_permissions") next.max_permissions = change.value
  else next[change.key] = change.value
  return next
}

function rawVal(policyObj, key) {
  return String(policyObj[key])
}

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
        passkey_supported: true,
        passkeys: [],
        pending_passkey_enrollments: [],
        recent_audit: [],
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
        passkey_supported: true,
        passkeys: [],
        pending_passkey_enrollments: [],
        recent_audit: [],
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
        passkey_supported: true,
        passkeys: [],
        pending_passkey_enrollments: [],
        recent_audit: [],
      },
    },
    upgrade: { build: { version: HUB, commit: "abc12345", target: "aarch64-apple-darwin" }, policy: "notify", own_policy: null, can: false, reason: "current", latest: null },
  },
]

const json = (route, body, status = 200) => route.fulfill({ status, contentType: "application/json", body: JSON.stringify(body) })

const routeApi = async (route) => {
  const req = route.request(), url = new URL(req.url()), p = url.pathname
  if (url.origin !== baseOrigin) return route.abort("blockedbyclient")
  if (!p.startsWith("/api/")) return route.continue()
  if (req.method() !== "GET") apiCalls.push({ method: req.method(), path: p, body: req.postDataJSON() })

  if (p === "/api/nodes") return json(route, { nodes })
  if (p === "/api/devices") return json(route, { devices: [], runtimes: [] })
  if (p === "/api/vitals") return json(route, { nodes: {} })
  if (p === "/api/node-harnesses") return json(route, { nodes: {} })
  if (p.startsWith("/api/node-harnesses/")) {
    const id = p.split("/").pop()
    const target = nodes.find((n) => n.node_id === id)
    return json(route, { report: { node: id, state: "reported", probed_at: NOW, harnesses: [], exec_allowed: !!target?.host?.policy?.policy?.exec } })
  }
  if (p === "/api/system/health") return json(route, { error: "forbidden" }, 403)
  if (p.startsWith("/api/node-harness-updates/")) {
    return json(route, { report: { node: p.split("/").pop(), checking: false, harnesses: [] }, runs: {}, retryable_unknown: [], auto_upgrade: { enabled: false, harnesses: {} }, at: NOW, error: null, code: null })
  }
  const logMatch = p.match(/^\/api\/nodes\/([^/]+)\/maintenance-log$/)
  if (logMatch && req.method() === "GET") {
    return json(route, { entries: maintenanceLogs[logMatch[1]] ?? [] })
  }

  const mac = nodes.find((n) => n.node_id === "n-macbook")

  if (p === "/api/nodes/n-macbook/policy/tighten" && req.method() === "POST") {
    const body = req.postDataJSON()
    const prev = rawVal(mac.host.policy.policy, body.change.key)
    const nextPolicy = applyPolicyChange(mac.host.policy.policy, body.change)
    mac.host.policy = {
      ...mac.host.policy,
      policy: nextPolicy,
    }
    recordAudit("n-macbook", {
      action: "tighten",
      path: "web_direct",
      actor: "u1",
      key: body.change.key,
      from_value: prev,
      to_value: String(body.change.value),
    })
    return json(route, { policy: mac.host.policy })
  }

  if (p === "/api/nodes/n-macbook/policy/passkeys/register/start" && req.method() === "POST") {
    const body = req.postDataJSON()
    pendingEnrollLabel = body.label
    return json(route, {
      challenge_id: "pkr_1",
      key_id: "npk_1",
      expires_at: NOW + 120_000,
      options: {
        publicKey: {
          rp: { name: "Steve Node Policy", id: baseHost },
          user: { id: "b3duZXI", name: "owner:npk_1", displayName: "Owner" },
          challenge: "Y2hhbGxlbmdl",
          pubKeyCredParams: [{ type: "public-key", alg: -7 }],
          excludeCredentials: [],
        },
      },
    })
  }

  if (p === "/api/nodes/n-macbook/policy/passkeys/register/finish" && req.method() === "POST") {
    mac.host.policy = {
      ...mac.host.policy,
      pending_passkey_enrollments: [
        {
          request_id: "pke_1",
          key_id: "npk_1",
          label: pendingEnrollLabel,
          rp_id: baseHost,
          origin: baseOrigin,
          fingerprint: "sha256:testfp01",
          status: "pending",
          requested_by: "u1",
          created_at: NOW,
          expires_at: NOW + 900_000,
        },
      ],
    }
    return json(route, { policy: mac.host.policy })
  }

  const revokeKeyMatch = p.match(/^\/api\/nodes\/n-macbook\/policy\/passkeys\/([^/]+)$/)
  if (revokeKeyMatch && req.method() === "DELETE") {
    const keyId = revokeKeyMatch[1]
    const removed = (mac.host.policy.passkeys ?? []).find((k) => k.id === keyId)
    mac.host.policy = {
      ...mac.host.policy,
      passkeys: (mac.host.policy.passkeys ?? []).filter((k) => k.id !== keyId),
    }
    recordAudit("n-macbook", {
      action: "passkey_revoke",
      path: "web_direct",
      actor: "u1",
      passkey_id: keyId,
      passkey_label: removed?.label ?? keyId,
      passkey_fingerprint: removed?.fingerprint ?? "sha256:testfp01",
    })
    return json(route, { policy: mac.host.policy })
  }

  if (p === "/api/nodes/n-macbook/policy/relax/start" && req.method() === "POST") {
    const body = req.postDataJSON()
    const key = body.change.key
    return json(route, {
      challenge_id: "pch_1",
      expires_at: NOW + 120_000,
      summary: {
        version: 1,
        node_id: "n-macbook",
        key,
        from_value: rawVal(mac.host.policy.policy, key),
        to_value: String(body.change.value),
        issued_at: NOW,
        expires_at: NOW + 120_000,
        nonce: "nonce1",
      },
      options: {
        publicKey: {
          challenge: "cmVsYXhfZGlnZXN0",
          rpId: baseHost,
          allowCredentials: [{ type: "public-key", id: "Y3JlZF9tYWNib29r" }],
          userVerification: "required",
        },
      },
    })
  }

  if (p === "/api/nodes/n-macbook/policy/relax/finish" && req.method() === "POST") {
    const body = req.postDataJSON()
    const prev = rawVal(mac.host.policy.policy, body.change.key)
    const nextPolicy = applyPolicyChange(mac.host.policy.policy, body.change)
    const usedKey = mac.host.policy.passkeys?.[0]
    mac.host.policy = {
      ...mac.host.policy,
      policy: nextPolicy,
      passkeys: (mac.host.policy.passkeys ?? []).map((k, idx) => (idx === 0 ? { ...k, last_used_at: NOW + 5_000 } : k)),
    }
    recordAudit("n-macbook", {
      action: "relax",
      path: "web_passkey",
      actor: "u1",
      passkey_id: usedKey?.id ?? "npk_1",
      passkey_label: usedKey?.label ?? pendingEnrollLabel,
      passkey_fingerprint: usedKey?.fingerprint ?? "sha256:testfp01",
      key: body.change.key,
      from_value: prev,
      to_value: String(body.change.value),
    })
    return json(route, { policy: mac.host.policy })
  }

  if (p === "/api/nodes/n-macbook/policy-requests" && req.method() === "POST") {
    const body = req.postDataJSON()
    const created = {
      request_id: `pol_ui${reqSeq++}`,
      change: body.change,
      status: "pending",
      requested_by: "owner",
      created_at: NOW,
      expires_at: NOW + 900_000,
    }
    mac.host.policy = {
      ...mac.host.policy,
      pending_requests: [...mac.host.policy.pending_requests.filter((r) => r.change.key !== body.change.key), created],
    }
    return json(route, { policy: mac.host.policy })
  }
  const cancelMatch = p.match(/^\/api\/nodes\/n-macbook\/policy-requests\/([^/]+)$/)
  if (cancelMatch && req.method() === "DELETE") {
    const id = cancelMatch[1]
    mac.host.policy = {
      ...mac.host.policy,
      pending_requests: mac.host.policy.pending_requests.filter((r) => r.request_id !== id),
      pending_passkey_enrollments: (mac.host.policy.pending_passkey_enrollments ?? []).filter((r) => r.request_id !== id),
    }
    return json(route, { policy: mac.host.policy })
  }
  if (p === "/api/nodes/upgrade-default") return json(route, { policy: "notify", hub: { version: HUB, commit: "abc", target: "x" }, drain_secs: 1800, health_secs: 180 })
  if (p === "/api/node-context") return json(route, { owner_context: "off" })
  if (p === "/api/node-tags") return json(route, { tags: {} })
  if (p === "/api/access") return json(route, { tokens: [], clients: [], current: null })
  errors.push(`unmocked ${req.method()} ${p}`)
  return json(route, {}, 404)
}

try {
  await page.route("**/*", routeApi)
  await page.goto(`${base}/test/fixtures/devices.html?strict#/devices/nodes/n-macbook/access`)

  const section = page.locator('[data-node-execution-policy="denied"]')
  await section.waitFor()
  await section.locator("[data-policy-security-note]").waitFor()
  const logCard = page.locator("[data-node-maintenance-log]")
  await logCard.waitFor()
  await logCard.locator("[data-maintenance-log-empty]").waitFor()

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

  // Safe-direction tightening applies immediately with zero modal and records to Maintenance & audit log.
  await section.locator('[data-policy-tighten="full_network"]').click()
  await logCard.getByText("full_network: true → false").waitFor()
  await logCard.getByText("页面直接生效").waitFor()
  assert.deepEqual(apiCalls.at(-1), {
    method: "POST",
    path: "/api/nodes/n-macbook/policy/tighten",
    body: { change: { key: "full_network", value: false } },
  })
  assert.equal(await page.locator("[data-policy-relax-dialog]").count(), 0)

  // Lowering max_permissions ("ask" < "auto") also tightens immediately; widening ("full_access" > "ask") keeps request flow until passkey approved.
  await section.locator('[data-choices="node-policy-max-permissions"] [data-choice="ask"]').click()
  await section.locator('[data-policy-tighten="max_permissions"]').click()
  await logCard.getByText("max_permissions: auto → ask").waitFor()

  await section.locator('[data-choices="node-policy-max-permissions"] [data-choice="full_access"]').click()
  assert.match(await section.locator('[data-policy-cli="max_permissions"]').innerText(), /steve node policy set max_permissions=full_access/)

  // Request exec=on via host confirmation before any passkey is enrolled -> shows "等宿主机确认" + approve command, then cancel.
  await section.locator('[data-policy-request="exec"]').click()
  const pendingBox = section.locator('[data-policy-pending="exec"]')
  await pendingBox.waitFor()
  assert.match(await pendingBox.innerText(), /等宿主机确认/)
  assert.match(await pendingBox.innerText(), /steve node policy approve pol_ui1/)
  await section.locator('[data-policy-cancel="pol_ui1"]').click()
  await page.waitForFunction(() => !document.querySelector('[data-policy-pending="exec"]'))

  // Enroll passkey -> pending host approval (`steve node policy approve pke_1`).
  const passkeysBox = section.locator("[data-policy-passkeys]")
  await passkeysBox.locator("[data-policy-passkey-label]").fill("My Work Passkey")
  await passkeysBox.locator("[data-policy-passkey-enroll]").click()
  const pendingKey = passkeysBox.locator('[data-policy-passkey-pending="pke_1"]')
  await pendingKey.waitFor()
  assert.match(await pendingKey.innerText(), /My Work Passkey/)
  assert.match(await pendingKey.innerText(), /steve node policy approve pke_1/)
  const callsAfterCreate = await page.evaluate(() => window.__webauthnCalls)
  assert.equal(callsAfterCreate.at(-1).kind, "create")

  // Simulate host approving pke_1 -> key appears in enrolled list & unlock passkey relax buttons.
  const macbook = nodes.find((n) => n.node_id === "n-macbook")
  macbook.host.policy = {
    ...macbook.host.policy,
    pending_passkey_enrollments: [],
    passkeys: [
      {
        id: "npk_1",
        label: "My Work Passkey",
        rp_id: baseHost,
        origin: baseOrigin,
        fingerprint: "sha256:testfp01",
        enrolled_by: "u1",
        enrolled_at: NOW + 10_000,
      },
    ],
  }
  recordAudit("n-macbook", {
    action: "passkey_enroll",
    path: "host_approve",
    actor: "u1",
    passkey_id: "npk_1",
    passkey_label: "My Work Passkey",
    passkey_fingerprint: "sha256:testfp01",
  })
  await page.reload()
  await page.locator('[data-policy-passkey="npk_1"]').waitFor()
  await page.locator("[data-node-maintenance-log]").getByText("登记密钥").first().waitFor()

  // Test host-confirmation fallback inside the plain-language confirmation dialog on `jobs`.
  await page.locator('[data-policy-relax="jobs"]').click()
  const fallbackDialog = page.locator("[data-policy-relax-dialog]")
  await fallbackDialog.waitFor()
  await fallbackDialog.locator("[data-policy-relax-fallback-host]").click()
  await page.locator('[data-policy-pending="jobs"]').waitFor()
  await page.locator('[data-policy-cancel="pol_ui2"]').click()

  // Widen `exec=on` with passkey: verify plain-language summary + residual risk notice, then confirm WebAuthn signature.
  await page.locator('[data-policy-relax="exec"]').click()
  const relaxDialog = page.locator("[data-policy-relax-dialog]")
  await relaxDialog.waitFor()
  const modalText = await relaxDialog.innerText()
  assert.match(modalText, /Remote MacBook/)
  assert.match(modalText, /exec=on/)
  await relaxDialog.locator("[data-policy-relax-residual-warning]").waitFor()
  await relaxDialog.locator("[data-policy-relax-confirm]").click()

  const allowedSection = page.locator('[data-node-execution-policy="allowed"]')
  await allowedSection.waitFor()
  assert.match(await allowedSection.locator('[data-policy-cli="exec"]').innerText(), /steve node policy set exec=off/)
  const callsAfterGet = await page.evaluate(() => window.__webauthnCalls)
  assert.equal(callsAfterGet.at(-1).kind, "get")
  await page.locator("[data-node-maintenance-log]").getByText("exec: false → true").first().waitFor()
  await page.locator("[data-node-maintenance-log]").getByText("通行密钥验证").first().waitFor()
  await page.locator("[data-node-maintenance-log]").getByText("My Work Passkey").first().waitFor()

  // Revoke passkey -> enrolled key removed & audited, and widening buttons revert to host confirmation.
  await allowedSection.locator('[data-policy-passkey-revoke="npk_1"]').click()
  await allowedSection.locator("[data-policy-passkeys-empty]").waitFor()
  await page.locator("[data-node-maintenance-log]").getByText("撤销密钥").first().waitFor()

  // Offline Node: clear offline banner + online controls disabled + local single-line CLI still available.
  await page.goto(`${base}/test/fixtures/devices.html?strict#/devices/nodes/n-offline/access`)
  const offlineSection = page.locator('[data-node-execution-policy="denied"]')
  await offlineSection.waitFor()
  await offlineSection.locator('[data-policy-banner="offline"]').waitFor()
  assert.equal(await offlineSection.locator('[data-policy-request="exec"]').isDisabled(), true)
  assert.match(await offlineSection.locator('[data-policy-cli="exec"]').innerText(), /steve node policy set exec=on/)

  // Reload error Node: parse error surfaced cleanly while keeping previous ceiling.
  await page.goto(`${base}/test/fixtures/devices.html?strict#/devices/nodes/n-broken/access`)
  const brokenSection = page.locator('[data-node-execution-policy="allowed"]')
  await brokenSection.waitFor()
  const reloadBanner = brokenSection.locator('[data-policy-banner="reload_error"]')
  await reloadBanner.waitFor()
  assert.match(await reloadBanner.innerText(), /unknown field `typo`/)

  // Re-enroll one key for the English locale view so passkey relax button & Maintenance & audit log render in en-US.
  macbook.host.policy.passkeys = [
    {
      id: "npk_en",
      label: "English Test Key",
      rp_id: baseHost,
      origin: baseOrigin,
      fingerprint: "sha256:enkey001",
      enrolled_by: "u1",
      enrolled_at: NOW + 20_000,
    },
  ]

  // English locale renders cleanly with zero missing keys or horizontal overflow.
  const enPage = await browser.newPage({ locale: "en-US", viewport: { width: 1280, height: 960 } })
  enPage.setDefaultTimeout(12_000)
  await installWebAuthnMock(enPage)
  enPage.on("pageerror", (e) => errors.push(e.message))
  await enPage.route("**/*", routeApi)
  await enPage.goto(`${base}/test/fixtures/devices.html?strict#/devices/nodes/n-macbook/access`)
  const enSection = enPage.locator('[data-node-execution-policy="allowed"]')
  await enSection.getByText("Execution policy").waitFor()
  await enSection.getByText("Disable now").first().waitFor()
  await enSection.getByText("Relax with passkey").first().waitFor()
  const enLog = enPage.locator("[data-node-maintenance-log]")
  await enLog.getByText("Maintenance & audit log").waitFor()
  await enLog.getByText("Passkey verified").first().waitFor()
  assert.doesNotMatch(await enSection.innerText(), /devices:sandbox\.policy\./)
  assert.doesNotMatch(await enLog.innerText(), /devices:maintenanceLog\./)
  assert.ok(await enPage.evaluate(() => document.documentElement.scrollWidth <= innerWidth), "en desktop fits without horizontal overflow")
  await enPage.close()

  assert.deepEqual(errors, [])
  console.log("ok: node-policy browser smoke passed (tighten, enroll, passkey relax modal, revoke, maintenance log, offline, reload_error, en locale)")
} finally {
  await browser.close()
}
