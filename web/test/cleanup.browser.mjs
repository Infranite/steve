// Real cleanup/disconnect components with mocked Hub responses. No live API is reachable.
import assert from "node:assert/strict"
import { mkdir } from "node:fs/promises"
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright")
const browser = await chromium.launch({ headless: true, ...(process.env.PLAYWRIGHT_EXECUTABLE ? { executablePath: process.env.PLAYWRIGHT_EXECUTABLE } : {}) })
const base = process.env.STEVE_TEST_WEB || "http://127.0.0.1:5196"
const shots = process.env.STEVE_TEST_SHOTS
if (shots) await mkdir(shots, { recursive: true })
const results = []
try {
  for (const width of [390, 1280]) for (const mode of ["single", "changed", "multi", "multi-retry", "upstream", "upstream-optout", "preview-timeout", "integrations-sse", "account-sse"]) {
    const page = await browser.newPage({ locale: "zh-CN", viewport: { width, height: 900 } })
    const errors = [], unexpected = [], mutations = []
    let pluginListCalls = 0
    let previewCalls = 0
    let allowPreviewReply = mode !== "preview-timeout"
    let failAlphaOnce = mode === "multi-retry"
    let disconnected = false
    page.on("pageerror", e => errors.push(e.message))
    const plan = body => {
      const ids = body.level === "all" ? (body.connection_id === "beta" ? ["beta-decision"] : ["alpha-open", "alpha-resolved"]) : []
      return { name: "测试接入", level: body.level, spaces: 1, messages: 31, messages_purged: 2, contacts: 4, accounts: 4, decisions: ids.length, decision_ids: ids, kept: [], kept_count: 0 }
    }
    const isUpstreamMode = mode === "upstream" || mode === "upstream-optout" || mode === "multi-retry" || mode === "integrations-sse" || mode === "account-sse"
    await page.route("**/*", route => {
      const request = route.request(), u = new URL(request.url())
      const reply = (data, status = 200) => route.fulfill({ status, contentType: "application/json", body: JSON.stringify(data) })
      if (u.origin !== base) { unexpected.push(request.url()); return route.abort("blockedbyclient") }
      if (!u.pathname.startsWith("/api/")) return route.continue()
      if (u.pathname === "/api/connections/integrations") {
        const conn = {
          id: "alpha", account_id: "acc-1", adapter: "ext_ws", adapter_name: "外部渠道", identity: "self",
          name: "示例插件", handle: "u1", status: "ok", health: { last_ok: 1, last_error: "", error_at: 0 },
          last_sync: 1, capabilities: [{ area: "channel", state: "on", missing_scopes: [], suggested_scopes: [], caps: ["msg.receive"] }],
          installed: true,
        }
        return reply({
          areas: [{ id: "channel", label: "消息" }],
          callback_urls: [],
          providers: [{
            id: "ext_ws", name: "外部渠道", status: "supported",
            adapters: [{ id: "ext_ws", name: "外部渠道", identity: "self", auth: "credential", device: false, capabilities: [], pairing: null, channel: null }],
            areas: [{ area: "channel", state: "supported" }],
            connections: disconnected ? [] : [conn],
          }],
          installations: disconnected ? [] : [{
            id: "inst-1", provider: "ext_ws", provider_name: "外部渠道", name: "示例插件",
            status: "ok", missing: 0, identities: [{ kind: "you", connection: conn }],
          }],
        })
      }
      if (u.pathname === "/api/plugins" && request.method() === "GET") {
        pluginListCalls++
        return reply({ target: "fixture", owner: false, stores: [] })
      }
      if (u.pathname === "/api/channels/accounts") return reply([])
      if (u.pathname === "/api/channels/cleanup/leftovers") return reply([])
      if (u.pathname === "/api/stewards/connection/alpha") return reply({ object: { type: "connection", id: "alpha", name: "示例插件", type_label: "连接" }, stewards: [] })
      if (u.pathname === "/api/connections" && request.method() === "GET") return reply([])
      if (u.pathname === "/api/channels" && request.method() === "GET") return reply({ accounts: [] })
      if (u.pathname === "/api/spaces" && request.method() === "GET") return reply([])
      if (u.pathname === "/api/personas" && request.method() === "GET") return reply([])
      if (u.pathname === "/api/accounts/acc-1") {
        return reply({
          id: "acc-1", system: { id: "ext_ws", name: "外部渠道", kind: "comm" },
          party: { id: "p-me", name: "我", type: "person", is_me: true },
          kind: "personal", handle: "u1", display_name: "示例插件账号",
          verified: true, confidence: 1, source: "connect", source_label: "已接入",
          connection: disconnected ? null : { id: "alpha", status: "ok", caps: ["msg.receive"], last_sync: 1, adapter: "ext_ws" },
          vault_items: [], revision: 1,
        })
      }
      if (u.pathname === "/api/connections/alpha" && request.method() === "GET") {
        if (disconnected) return reply({ error: "not found" }, 404)
        return reply({
          id: "alpha", account_id: "acc-1", adapter: "ext_ws", auth: "credential", status: "ok",
          caps: ["msg.receive"], available_caps: ["msg.receive"],
          health: { last_ok: 1, last_error: "", error_at: 0 }, last_sync: 1, installed: true,
        })
      }
      if (u.pathname === "/api/connections/adapters") {
        return reply([{ id: "ext_ws", system: "ext_ws", name: "外部渠道", auth: "credential", caps: ["msg.receive"], device: false }])
      }
      if (u.pathname === "/api/channels/cleanup/preview") {
        previewCalls++
        if (!allowPreviewReply) return
        return reply(plan(request.postDataJSON()))
      }
      if (/^\/api\/connections\/(alpha|beta)\/usage$/.test(u.pathname)) {
        const id = u.pathname.split("/")[3]
        return reply(isUpstreamMode
          ? { flows: [], sources: [], spaces: 1, upstream_credential: { supports_revoke: false, manual_hint: mode === "multi-retry" ? `${id}-revoke-cmd` : "example-gateway cred revoke <id>" } }
          : { flows: [], sources: [], spaces: 1 })
      }
      if (u.pathname === "/api/channels/cleanup") {
        const body = request.postDataJSON(); mutations.push({ type: "cleanup", body })
        if (mode === "changed") return reply({ error: "关联决定已变化，请重新预览并确认清理" }, 409)
        return reply({ ...plan(body), backup: "fixture-backup.sqlite3" })
      }
      if (/^\/api\/connections\/(alpha|beta)$/.test(u.pathname) && request.method() === "DELETE") {
        const id = u.pathname.split("/").at(-1)
        const revokeUpstream = u.searchParams.get("revoke_upstream") !== "false"
        mutations.push({ type: "disconnect", id, revokeUpstream })
        if (mode === "multi-retry" && id === "alpha" && failAlphaOnce) {
          failAlphaOnce = false
          return reply({ error: "模拟第二条连接暂时失败" }, 503)
        }
        disconnected = true
        if (!isUpstreamMode) return reply({})
        return reply(revokeUpstream
          ? { ok: true, usage: { flows: [], sources: [], spaces: 1 }, upstream_revoke: { status: mode === "account-sse" ? "failed" : "unsupported", ...(mode === "account-sse" ? { error: "upstream 502" } : {}) } }
          : { ok: true, usage: { flows: [], sources: [], spaces: 1 }, upstream_revoke: { status: "skipped" } })
      }
      unexpected.push(request.method() + " " + u.pathname); return route.abort("blockedbyclient")
    })
    await page.goto(
      base +
        "/test/fixtures/cleanup.html?mode=" +
        (mode === "upstream-optout" ? "upstream" : mode) +
        (mode === "preview-timeout" ? "&previewTimeoutMs=150" : ""),
    )
    const isChecked = (loc) => loc.evaluate((el) => el.checked === true || el.getAttribute("aria-checked") === "true")
    if (mode === "preview-timeout") {
      await page.locator("[data-cleanup-preview-error][data-cleanup-preview-timeout='true']").waitFor()
      assert.equal(await page.locator("[data-cleanup-confirm]").isDisabled(), true)
      const callsBeforeRetry = previewCalls
      assert.ok(callsBeforeRetry >= 1)
      allowPreviewReply = true
      await page.locator("[data-cleanup-preview-retry]").click()
      await page.locator("[data-cleanup-plan]").waitFor()
      assert.equal(previewCalls, callsBeforeRetry + 1)
      assert.equal(await page.locator("[data-cleanup-confirm]").isEnabled(), true)
      assert.equal(await page.evaluate(() => document.documentElement.scrollWidth > innerWidth), false, "no horizontal overflow")
      await page.locator("[data-cleanup-confirm]").click()
      await page.locator('[data-fixture-state="done"]').waitFor()
      await page.unrouteAll({ behavior: "ignoreErrors" })
      assert.deepEqual(unexpected, []); assert.deepEqual(errors, [])
      results.push({ width, mode, passed: true }); await page.close()
      continue
    }
    if (mode === "integrations-sse") {
      // Single-identity disconnect on IntegrationsRoute: revokeUpstream is checked by default,
      // unsupported revocation closes quietly with zero follow-up popup even after SSE detaches the card.
      await page.locator('[data-installation="inst-1"]').waitFor()
      await page.locator('[data-disconnect-identity="you"]').click()
      const cb = page.locator("[data-disconnect-revoke-upstream]")
      await cb.waitFor()
      assert.equal(await isChecked(cb), true, "revoke upstream option must be checked by default")
      await page.locator("[data-disconnect-confirm]").click()
      await page.evaluate(() => window.__emitHubEvent({ type: "connection", id: "alpha", ws: "default", rev: 1 }))
      await page.locator('[data-installation="inst-1"]').waitFor({ state: "detached" })
      await page.locator("[data-disconnect-dialog]").waitFor({ state: "detached" })
      assert.equal(await page.locator("[data-disconnect-upstream-result]").count(), 0)
      assert.deepEqual(mutations, [{ type: "disconnect", id: "alpha", revokeUpstream: true }])
      assert.equal(pluginListCalls, 1, "IntegrationsRoute provider view must fetch GET /api/plugins once")
      assert.deepEqual(unexpected, []); assert.deepEqual(errors, [])
      results.push({ width, mode, passed: true }); await page.close()
      continue
    }
    if (mode === "account-sse") {
      // AccountDetail disconnect: default-checked revokeUpstream; even when upstream fails,
      // dialog closes quietly with zero follow-up popup (failure goes to audit/metrics only).
      await page.locator('[data-connection="alpha"]').waitFor()
      await page.locator("[data-disconnect]").click()
      const cb = page.locator("[data-disconnect-revoke-upstream]")
      await cb.waitFor()
      assert.equal(await isChecked(cb), true, "revoke upstream option must be checked by default")
      await page.locator("[data-disconnect-confirm]").click()
      await page.evaluate(() => window.__emitHubEvent({ type: "connection", id: "alpha", ws: "default", rev: 1 }))
      await page.locator('[data-connection="alpha"]').waitFor({ state: "detached" })
      await page.locator("[data-disconnect-dialog]").waitFor({ state: "detached" })
      assert.equal(await page.locator("[data-disconnect-upstream-result]").count(), 0)
      assert.deepEqual(mutations, [{ type: "disconnect", id: "alpha", revokeUpstream: true }])
      assert.equal(pluginListCalls, 0)
      assert.deepEqual(unexpected, []); assert.deepEqual(errors, [])
      results.push({ width, mode, passed: true }); await page.close()
      continue
    }
    if (mode === "multi-retry") {
      // Default-checked revokeUpstream; beta succeeds, alpha fails once, retry skips beta and closes cleanly with no popup.
      const cb = page.locator("[data-disconnect-revoke-upstream]")
      await cb.waitFor()
      assert.equal(await isChecked(cb), true)
      await page.locator("[data-disconnect-confirm]").click()
      await page.locator("[data-toast-id]").getByText("模拟第二条连接暂时失败", { exact: true }).waitFor()
      // Retry: must NOT call DELETE /api/connections/beta again.
      await page.locator("[data-disconnect-confirm]").click()
      await page.locator('[data-fixture-state="done"]').waitFor()
      assert.equal(await page.locator("[data-disconnect-upstream-result]").count(), 0)
      assert.deepEqual(mutations, [
        { type: "disconnect", id: "beta", revokeUpstream: true },
        { type: "disconnect", id: "alpha", revokeUpstream: true },
        { type: "disconnect", id: "alpha", revokeUpstream: true },
      ])
      assert.equal(pluginListCalls, 0)
      assert.deepEqual(unexpected, []); assert.deepEqual(errors, [])
      results.push({ width, mode, passed: true }); await page.close()
      continue
    }
    if (mode === "upstream") {
      // Default: checkbox is checked, no manual hint/copy box, DELETE revokes by default, closes directly with quiet toast.
      const cb = page.locator("[data-disconnect-revoke-upstream]")
      await cb.waitFor()
      assert.equal(await isChecked(cb), true, "revoke upstream option must be checked by default")
      assert.equal(await page.locator("[data-upstream-copy-text]").count(), 0)
      assert.equal(await page.evaluate(() => document.documentElement.scrollWidth > innerWidth), false, "no horizontal overflow")
      await page.locator("[data-disconnect-confirm]").click()
      await page.locator('[data-fixture-state="done"]').waitFor()
      await page.locator("[data-toast-id]").getByText("已断开", { exact: true }).waitFor()
      assert.equal(await page.locator("[data-disconnect-upstream-result]").count(), 0)
      assert.deepEqual(mutations, [{ type: "disconnect", id: "alpha", revokeUpstream: true }])
      assert.equal(pluginListCalls, 0)
      assert.deepEqual(unexpected, []); assert.deepEqual(errors, [])
      results.push({ width, mode, passed: true }); await page.close()
      continue
    }
    if (mode === "upstream-optout") {
      // Explicit opt-out: unchecking sends revoke_upstream=false and closes directly with zero popup.
      const cb = page.locator("[data-disconnect-revoke-upstream]")
      await cb.waitFor()
      assert.equal(await isChecked(cb), true)
      await cb.click()
      assert.equal(await isChecked(cb), false)
      assert.equal(await page.evaluate(() => document.documentElement.scrollWidth > innerWidth), false, "no horizontal overflow")
      await page.locator("[data-disconnect-confirm]").click()
      await page.locator('[data-fixture-state="done"]').waitFor()
      assert.equal(await page.locator("[data-disconnect-upstream-result]").count(), 0)
      assert.deepEqual(mutations, [{ type: "disconnect", id: "alpha", revokeUpstream: false }])
      assert.equal(pluginListCalls, 0)
      assert.deepEqual(unexpected, []); assert.deepEqual(errors, [])
      results.push({ width, mode, passed: true }); await page.close()
      continue
    }
    await page.locator('[data-cleanup-choice="all"]').click()
    await page.locator("[data-cleanup-plan]").filter({ hasText: mode === "multi" ? "3 个关联决定" : "2 个关联决定" }).waitFor()
    assert.match(await page.locator("[data-cleanup-undo-note]").innerText(), /不能再撤销.*历史仍会保留/)
    assert.match(await page.locator("[data-cleanup-plan]").innerText(), /条保留消息的正文和附件/)
    const confirm = page.locator(mode === "multi" ? "[data-disconnect-confirm]" : "[data-cleanup-confirm]")
    assert.equal(await confirm.isDisabled(), true, "name confirmation remains required")
    await page.locator("[data-cleanup-typed]").fill("测试接入")
    await confirm.waitFor({ state: "visible" })
    assert.equal(await confirm.isEnabled(), true)
    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth > innerWidth), false, "no horizontal overflow")
    if (shots) await page.screenshot({ path: `${shots}/cleanup-${mode}-${width}.png`, fullPage: true })
    await confirm.click()
    if (mode === "changed") {
      await page.locator("[data-toast-id]").getByText("关联决定已变化，请重新预览并确认清理", { exact: true }).waitFor() // the toast; its screen-reader copy says the same
      // an error raised from the dialog's own action stays clear of the dialog: above or beside its card, or – when the
      // card leaves no room anywhere – pinned to the window's top, clear of the dialog's fields and buttons
      await page.waitForTimeout(700) // the toast and the card settle
      const geo = await page.evaluate(() => {
        const box = el => { const r = el?.getBoundingClientRect(); return r && { top: r.top, bottom: r.bottom, left: r.left, right: r.right } }
        return {
          panel: box(document.querySelector(".ui-dlgc > .ui-dlgc__panel")),
          toasts: [...document.querySelectorAll("[data-toast-id]")].map(box),
          fields: [...document.querySelectorAll(".ui-dlgc__panel input, .ui-dlgc__panel textarea, .ui-dlgc__panel button:not(.ui-dlgc__close)")].map(box),
          edge: document.querySelector(".ui-tsc")?.getAttribute("data-y"),
        }
      })
      const meets = (a, b) => a.top < b.bottom && a.bottom > b.top && a.left < b.right && a.right > b.left
      assert(geo.panel && geo.toasts.length, "dialog and toast are both up")
      if (geo.panel.top >= 96) assert(geo.toasts.every(t => !meets(t, geo.panel)), `toast ${JSON.stringify(geo.toasts)} overlaps dialog ${JSON.stringify(geo.panel)} at ${width}`)
      else {
        assert.equal(geo.edge, "top", "a dialog with no room above it sends the toast to the top")
        assert(geo.toasts.every(t => geo.fields.every(f => !meets(t, f))), `toast covers a field of the dialog at ${width}`)
      }
      assert.equal(await page.locator("[data-fixture-state]").getAttribute("data-fixture-state"), "open")
      assert.equal(mutations.length, 1, "failure must not disconnect or retry automatically")
      assert.equal(await confirm.isEnabled(), true)
    } else {
      await page.locator('[data-fixture-state="done"]').waitFor()
      if (mode === "multi") assert.deepEqual(mutations.filter(m => m.type === "disconnect").map(m => m.id), ["beta", "alpha"])
    }
    const cleanups = mutations.filter(m => m.type === "cleanup")
    assert.deepEqual(cleanups.map(m => [m.body.connection_id, m.body.decision_ids]), mode === "multi"
      ? [["alpha", ["alpha-open", "alpha-resolved"]], ["beta", ["beta-decision"]]]
      : [["alpha", ["alpha-open", "alpha-resolved"]]])
    assert(cleanups.every(m => m.body.confirm === true && m.body.level === "all"))
    assert.equal(pluginListCalls, 0)
    assert.deepEqual(unexpected, []); assert.deepEqual(errors, [])
    results.push({ width, mode, passed: true }); await page.close()
  }
  console.log(JSON.stringify({ passed: true, results, safety: "All API responses mocked; no real deletes" }))
} finally { await browser.close() }
