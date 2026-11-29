// Vite-only fixture over mocked Hub APIs: TriggerSection ignore-prefix add/reload/remove and
// at 390 and 1280 px (how a skipped or drafted trigger reads on the IM page is channel-states).
import assert from "node:assert/strict"
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright")
const web = process.env.STEVE_TEST_WEB || "http://127.0.0.1:5193"
const browser = await chromium.launch({ headless: true, ...(process.env.PLAYWRIGHT_EXECUTABLE ? { executablePath: process.env.PLAYWRIGHT_EXECUTABLE } : {}) })
try {
  for (const width of [390, 1280]) {
    let trigger = { on: true, words: ["/bot"], where: ["*"], who: ["me"], reply: "thread", mark: true, ignore_prefixes: [] }
    const page = await browser.newPage({ locale: "zh-CN", viewport: { width, height: 900 } })
    const errors = []
    page.on("pageerror", (e) => errors.push(e.message))
    await page.route("**/*", async (route) => {
      const req = route.request(), u = new URL(req.url())
      if (u.origin !== new URL(web).origin) return route.abort("blockedbyclient")
      if (!u.pathname.startsWith("/api/")) return route.continue()
      const m = req.method(), p = decodeURIComponent(u.pathname)
      if (p === "/api/channels/conn_me" && m === "GET") return route.fulfill({ json: { connection_id: "conn_me", mode: "self", trigger } })
      if (p === "/api/channels/conn_me" && m === "PATCH") {
        const body = req.postDataJSON()
        if (body?.trigger) trigger = { ...trigger, ...body.trigger }
        return route.fulfill({ json: { connection_id: "conn_me", mode: "self", trigger } })
      }
      if (p === "/api/spaces" && m === "GET") return route.fulfill({ json: [] })
      return route.fulfill({ status: 404, json: { error: "fixture" } })
    })
    await page.goto(`${web}/test/fixtures/personal-triggers.html?account=conn_me`)
    await page.locator("[data-trigger-prefix]").fill("BROWSER_AUTO:")
    await page.locator("[data-trigger-prefix-add]").click()
    await page.getByRole("button", { name: "移除前缀 BROWSER_AUTO:" }).waitFor()
    await page.reload()
    await page.getByRole("button", { name: "移除前缀 BROWSER_AUTO:" }).waitFor()
    assert.deepEqual(trigger.ignore_prefixes, ["BROWSER_AUTO:"])

    await page.goto(`${web}/test/fixtures/personal-triggers.html?account=conn_me`)
    await page.getByRole("button", { name: "移除前缀 BROWSER_AUTO:" }).click()
    await page.getByRole("button", { name: "移除前缀 BROWSER_AUTO:" }).waitFor({ state: "detached" })
    assert.deepEqual(trigger.ignore_prefixes, [])
    assert.deepEqual(errors, [])
    await page.close()
  }
  console.log("passed: mocked Hub API prefix add/reload/remove at 390/1280px")
} finally { await browser.close() }
