// Vite-only fixture; external Playwright prerequisite, API calls answered by the test.
// The running-status pill (affectUI Running Now): in the sidebar on a laptop, in the page header on a phone (and
// nothing there when no item is open); its counts are the items page's, Pause and Resume post the item's action,
// Open and 全部事项 lead to the items.
import assert from "node:assert/strict"
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright")
const browser = await chromium.launch({ headless: true, ...(process.env.PLAYWRIGHT_EXECUTABLE ? { executablePath: process.env.PLAYWRIGHT_EXECUTABLE } : {}) })
const base = process.env.STEVE_TEST_WEB || "http://127.0.0.1:5197"
const errors = []
const open = async (width, theme, query = "") => {
  const page = await browser.newPage({ locale: "zh-CN", viewport: { width, height: 800 }, reducedMotion: "reduce", colorScheme: theme })
  page.on("pageerror", (e) => errors.push(e.message))
  const posts = []
  await page.route((u) => u.pathname.startsWith("/api/"), (route) => {
    const r = route.request()
    if (r.method() === "POST" && /\/api\/items\/[^/]+\/actions$/.test(new URL(r.url()).pathname)) { posts.push([new URL(r.url()).pathname, r.postDataJSON()]); return route.fulfill({ status: 200, json: {} }) }
    return route.fulfill({ status: 503, json: { error: "fixture" } })
  })
  await page.goto(base + "/test/fixtures/running-pill.html" + query)
  await page.locator("h1").waitFor()
  return { page, posts }
}
try {
  for (const theme of ["dark", "light"]) {
    /* a laptop: the pill sits beside the Items page title (never in the sidebar or mobile header) */
    const { page, posts } = await open(1440, theme)
    assert.equal(await page.locator("[data-sidebar-running]").count(), 0, "sidebar no longer hosts the running pill")
    const side = page.locator("[data-items-activity] .ui-rnc__trigger")
    await side.waitFor()
    assert.equal(await page.locator(".steve-rn-head:visible").count(), 0, "no second pill in the header beside the desktop toolbar")
    // running pill trigger shows only active progress (waiting count belongs solely to sidebar 待我决定)
    assert.equal((await side.innerText()).replace(/\s+/g, " ").trim(), "1 进行中")
    const pill = page.locator("[data-items-activity]"), rows = pill.locator(".ui-rnc__row")
    assert.equal(await page.locator(".ui-rnc__row").count(), 0, "closed panels do not mount rows in either layout")
    await side.click()
    assert.deepEqual(await rows.evaluateAll((rs) => rs.map((r) => [r.dataset.id, r.dataset.state])), [["ST-53", "needs-you"], ["ST-48", "running"], ["ST-7", "paused"], ["ST-10", "paused"]], "what needs you, then what runs, then what is paused; nothing done")
    // a blocked item is opened, not resumed here, and is announced as paused, not as waiting on you
    const blocked = pill.locator('.ui-rnc__row[data-id="ST-10"] .ui-rnc__act button')
    assert.equal(await blocked.innerText(), "打开")
    assert.match(await blocked.getAttribute("aria-label"), /已暂停$/)
    // Pause and Resume ask for confirmation first: cancel posts nothing; confirm posts the item action
    await pill.locator('.ui-rnc__row[data-id="ST-48"] .ui-rnc__act button').click()
    await page.locator('[data-confirm-dialog="pause"]').waitFor()
    await page.locator('[data-confirm-cancel]').click()
    await page.locator('[data-confirm-dialog="pause"]').waitFor({ state: "detached" })
    assert.deepEqual(posts, [], "cancelling pause confirmation posts nothing")
    await side.click()
    await pill.locator('.ui-rnc__row[data-id="ST-48"] .ui-rnc__act button').click()
    await page.locator('[data-confirm-ok="pause"]').click()
    await page.locator('[data-confirm-dialog="pause"]').waitFor({ state: "detached" })
    await side.click()
    await pill.locator('.ui-rnc__row[data-id="ST-7"] .ui-rnc__act button').click()
    await page.locator('[data-confirm-dialog="resume"]').waitFor()
    await page.locator('[data-confirm-cancel]').click()
    await page.locator('[data-confirm-dialog="resume"]').waitFor({ state: "detached" })
    assert.equal(posts.length, 1, "cancelling resume confirmation posts nothing")
    await side.click()
    await pill.locator('.ui-rnc__row[data-id="ST-7"] .ui-rnc__act button').click()
    await page.locator('[data-confirm-ok="resume"]').click()
    await page.locator('[data-confirm-dialog="resume"]').waitFor({ state: "detached" })
    await page.waitForTimeout(100)
    assert.deepEqual(posts, [["/api/items/ST-48/actions", { action: "pause" }], ["/api/items/ST-7/actions", { action: "resume" }]])
    // Open leads to the item and closes the pill; 全部事项 to the items
    await side.click()
    await pill.locator('.ui-rnc__row[data-id="ST-53"] .ui-rnc__act button').click()
    assert.equal(new URL(page.url()).hash, "#/items/ST-53")
    assert.equal(await page.locator(".ui-rnc__row").count(), 0, "closing the panel removes its rows")
    await side.click()
    await pill.locator(".ui-rnc__all").click()
    assert.equal(new URL(page.url()).hash, "#/items")
    assert.equal(await page.locator(".ui-rnc__panel:visible").count(), 0)
    // the sidebar's 事项 carries the gray in-progress count (1 running, excluding waiting-on-you); 待我决定 keeps its orange badge
    assert.equal((await page.locator('[data-nav-count="items"]').innerText()).trim(), "1")
    assert.equal((await page.locator('[data-nav="inbox"]').locator("xpath=..").locator('[data-sidebar="menu-badge"]').innerText()).trim(), "1")
    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth > innerWidth), false)
    await page.close()

    /* a phone: the sidebar is away, so the pill sits in the page header; with nothing open, nothing there */
    const phone = (await open(390, theme)).page
    const head = phone.locator(".steve-rn-head .ui-rnc__trigger")
    await head.waitFor()
    assert.ok(await head.isVisible(), "the page header carries the pill on a phone")
    const hb = await head.boundingBox()
    assert.ok(hb.x + hb.width <= 390 + 0.5, "the header pill fits the phone")
    assert.equal(await phone.evaluate(() => document.documentElement.scrollWidth > innerWidth), false)
    await phone.close()
    const quiet = (await open(390, theme, "?none")).page
    await quiet.waitForTimeout(200)
    assert.equal(await quiet.locator(".steve-rn-head").count(), 0, "no pill in a phone's header when no item is open")
    await quiet.close()
  }
  assert.deepEqual(errors, [])
  console.log(JSON.stringify({ passed: true, scenarios: ["sidebar pill on a laptop, none in the header", "counts match the items page", "order and paused-graph Open label", "Pause/Resume post the item action", "Open and all items navigate", "phone header pill; none when nothing is open", "dark/light"] }))
} finally { await browser.close() }
