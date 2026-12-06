// Vite-only fixture: 设置 · 外观 · 字号 (per-kind font sizes for body, heading, meta, and code) and 减弱动态效果
// apply app-wide. Changing each text kind scales only its own CSS tokens (--type-scale-body/heading/meta/code) and
// updates the live preview without moving the others; choices persist per device in localStorage["steve-appearance"].
// 减弱动态效果 stops transitions and animations even when the system does not ask for less motion, persists per
// device in localStorage["steve-look"], and follows OS prefers-reduced-motion when unset (no Hub round-trip).
import assert from "node:assert/strict"
import { mkdir } from "node:fs/promises"
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright")
const browser = await chromium.launch({ headless: true, ...(process.env.PLAYWRIGHT_EXECUTABLE ? { executablePath: process.env.PLAYWRIGHT_EXECUTABLE } : {}) })
const base = process.env.STEVE_TEST_WEB || "http://127.0.0.1:5197"
const shots = process.env.STEVE_TEST_SHOTS
if (shots) await mkdir(shots, { recursive: true })

const errors = []
const state = (settings, wsRole = "owner", owner = true) => ({ workspace: { id: "ws_1", name: "Steve", item_prefix: "ST", role: wsRole }, workspaces: [{ id: "ws_1", name: "Steve", item_prefix: "ST", role: wsRole }], items: [], bots: [], allBots: [], projects: [], sessions: [], decisions: [], recent: [], thread: [], tags: [], tagUses: {}, settings, devices: [], runtimes: [], owner })
const px = (page, sel, prop = "fontSize") => page.locator(sel).first().evaluate((el, p) => getComputedStyle(el)[p], prop)
const html = (page) => page.evaluate(() => document.documentElement.className)
const checked = (page, kind, id) => page.locator(`[data-type-size="${kind}"] [data-seg="${id}"]`).evaluate((el) => el.getAttribute("aria-checked") ?? el.getAttribute("aria-selected"))

try {
  for (const [width, theme] of [[1440, "light"], [390, "dark"]]) {
    const tag = `${width}-${theme}`
    /* the Hub's settings: what PATCH /api/settings saved, what GET /api/shell returns */
    const hub = { reduceMotion: "关", onboard: "1" }, saved = []
    const ctx = await browser.newContext({ locale: "zh-CN", reducedMotion: "no-preference", colorScheme: theme, viewport: { width, height: 900 } })
    await ctx.addInitScript(() => { localStorage.setItem("steve-lang", "zh-CN"); localStorage.setItem("steve-onboarded", "1") })
    await ctx.route((u) => u.pathname.startsWith("/api/"), async (route) => {
      const r = route.request(), path = new URL(r.url()).pathname
      if (path === "/api/shell") return route.fulfill({ status: 200, contentType: "application/json", body: JSON.stringify(state(hub)) })
      if (path === "/api/settings" && r.method() === "PATCH") { const p = r.postDataJSON(); saved.push(p); Object.assign(hub, p); return route.fulfill({ status: 200, contentType: "application/json", body: "{}" }) }
      return route.fulfill({ status: 404, contentType: "application/json", body: JSON.stringify({ error: "fixture" }) })
    })
    const page = await ctx.newPage()
    page.on("pageerror", (e) => errors.push(`${tag}: ${e.message}`))
    await page.goto(base + `/test/fixtures/look.html${theme === "dark" ? "?theme=dark" : ""}#/settings/look`)
    await page.locator('[data-switch="reduce-motion"]').waitFor()
    await page.locator('[data-type-size="body"] [data-seg="xl"]').waitFor()
    assert.equal(await page.locator('[data-settings-pane="look"] [data-ask-steve]').count(), 0, `${tag}: Appearance pane must not render AskSteve`)
    assert.match(await page.locator('[data-settings-pane="look"]').innerText(), /只影响这台设备/, `${tag}: device-only note shown`)

    /* standard defaults: each kind has its designed baseline, transitions run */
    const seg = await px(page, '[data-type-size="body"] [data-seg="xl"]')
    assert.equal(await px(page, "[data-sample-body]"), "14px", `${tag}: type-body at 标准`)
    assert.equal(await px(page, "[data-sample-body]", "lineHeight"), "22px")
    assert.equal(await px(page, "[data-sample-sm]"), "14px", `${tag}: text-sm at 标准`)
    assert.equal(await px(page, "[data-sample-heading]"), "20px", `${tag}: type-title at 标准`)
    assert.equal(await px(page, "[data-sample-meta]"), "12px", `${tag}: type-footnote at 标准`)
    assert.equal(await px(page, "[data-sample-code]"), "12.5px", `${tag}: type-code at 标准`)
    assert.equal(await px(page, "[data-sample-button]", "transitionDuration"), "0.12s", `${tag}: buttons ease their colours`)
    assert.doesNotMatch(await html(page), /font-large|reduce-motion/)

    /* body -> xl: body & affectUI control grow 1.25x; heading, meta and code stay untouched */
    await page.locator('[data-type-size="body"] [data-seg="xl"]').click()
    await page.waitForFunction(() => document.documentElement.dataset.typeSizeBody === "xl")
    assert.equal(await px(page, "[data-sample-body]"), "17.5px", `${tag}: type-body at xl`)
    assert.equal(await px(page, "[data-sample-body]", "lineHeight"), "27.5px")
    assert.equal(await px(page, "[data-sample-sm]"), "17.5px", `${tag}: text-sm at xl`)
    assert.equal(await px(page, '[data-appearance-preview] [data-preview-kind="body"]'), "17.5px", `${tag}: preview body scales`)
    assert.equal(await page.locator('[data-type-size-px="body"]').innerText(), "17.5 px")
    assert.equal(parseFloat(await px(page, '[data-type-size="body"] [data-seg="xl"]')), parseFloat(seg) * 1.25, `${tag}: an affectUI control's own size follows body scale`)
    assert.equal(await px(page, "[data-sample-heading]"), "20px", `${tag}: heading unchanged when body changes`)
    assert.equal(await px(page, "[data-sample-meta]"), "12px", `${tag}: meta unchanged when body changes`)
    assert.equal(await px(page, "[data-sample-code]"), "12.5px", `${tag}: code unchanged when body changes`)

    /* heading -> sm: heading shrinks without touching body, meta or code */
    await page.locator('[data-type-size="heading"] [data-seg="sm"]').click()
    await page.waitForFunction(() => document.documentElement.dataset.typeSizeHeading === "sm")
    assert.equal(await px(page, "[data-sample-heading]"), "17.5px", `${tag}: type-title at sm`)
    assert.equal(await px(page, '[data-appearance-preview] [data-preview-kind="heading"]'), "13.125px", `${tag}: preview heading scales`)
    assert.equal(await page.locator('[data-type-size-px="heading"]').innerText(), "17.5 px")
    assert.equal(await px(page, "[data-sample-body]"), "17.5px")
    assert.equal(await px(page, "[data-sample-meta]"), "12px")
    assert.equal(await px(page, "[data-sample-code]"), "12.5px")

    /* meta -> lg: meta grows without touching body, heading or code */
    await page.locator('[data-type-size="meta"] [data-seg="lg"]').click()
    await page.waitForFunction(() => document.documentElement.dataset.typeSizeMeta === "lg")
    assert.equal(await px(page, "[data-sample-meta]"), "13.5px", `${tag}: type-footnote at lg`)
    assert.equal(await px(page, '[data-appearance-preview] [data-preview-kind="meta"]'), "13.5px", `${tag}: preview meta scales`)
    assert.equal(await page.locator('[data-type-size-px="meta"]').innerText(), "13.5 px")
    assert.equal(await px(page, "[data-sample-body]"), "17.5px")
    assert.equal(await px(page, "[data-sample-heading]"), "17.5px")
    assert.equal(await px(page, "[data-sample-code]"), "12.5px")

    /* code -> xl: code grows without touching body, heading or meta */
    await page.locator('[data-type-size="code"] [data-seg="xl"]').click()
    await page.waitForFunction(() => document.documentElement.dataset.typeSizeCode === "xl")
    assert.equal(await px(page, "[data-sample-code]"), "15.625px", `${tag}: type-code at xl`)
    assert.equal(await px(page, '[data-appearance-preview] [data-preview-kind="code"]'), "15.625px", `${tag}: preview code scales`)
    assert.equal(await page.locator('[data-type-size-px="code"]').innerText(), "15.6 px")
    assert.equal(await px(page, "[data-sample-body]"), "17.5px")
    assert.equal(await px(page, "[data-sample-heading]"), "17.5px")
    assert.equal(await px(page, "[data-sample-meta]"), "13.5px")

    /* set all four kinds to xl and verify no sideways page overflow */
    await page.locator('[data-type-size="heading"] [data-seg="xl"]').click()
    await page.locator('[data-type-size="meta"] [data-seg="xl"]').click()
    await page.waitForFunction(() => document.documentElement.dataset.typeSizeHeading === "xl" && document.documentElement.dataset.typeSizeMeta === "xl")
    assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), `${tag}: the page stayed within viewport at all xl`)
    if (shots) await page.screenshot({ path: `${shots}/look-xl-${tag}.png`, fullPage: true })

    /* 减弱动态效果: saved ONLY on this device, and transitions stop although the system does not ask for it */
    await page.locator('[data-switch="reduce-motion"]').click()
    await page.waitForFunction(() => document.documentElement.classList.contains("reduce-motion"))
    assert.equal(saved.length, 0, `${tag}: toggling reduceMotion sends zero PATCH /api/settings`)
    assert.deepEqual(JSON.parse(await page.evaluate(() => localStorage.getItem("steve-look"))), { reduceMotion: true })
    assert.equal(await px(page, "[data-sample-button]", "transitionDuration"), "0.001s", `${tag}: the transition is gone`)
    assert.equal(await page.evaluate(async () => (await import("/src/lib/motion.ts")).reducedMotion()), true, "script animations ask the same question")

    /* a reload: per-device typeSizes and device reduceMotion both survive even if Hub sends stale reduceMotion */
    Object.assign(hub, { reduceMotion: "关" })
    await page.reload()
    await page.locator('[data-switch="reduce-motion"]').waitFor()
    await page.locator('[data-type-size="body"] [data-seg="xl"]').waitFor()
    assert.match(await html(page), /reduce-motion/)
    assert.equal(await page.locator('[data-switch="reduce-motion"]').isChecked(), true)
    assert.equal(await px(page, "[data-sample-body]"), "17.5px", `${tag}: body xl survives reload`)
    assert.equal(await px(page, "[data-sample-heading]"), "25px", `${tag}: heading xl survives reload`)
    assert.equal(await px(page, "[data-sample-meta]"), "15px", `${tag}: meta xl survives reload`)
    assert.equal(await px(page, "[data-sample-code]"), "15.625px", `${tag}: code xl survives reload`)
    for (const kind of ["body", "heading", "meta", "code"]) {
      assert.equal(await checked(page, kind, "xl"), "true", `${tag}: ${kind} shows xl`)
    }
    assert.deepEqual(JSON.parse(await page.evaluate(() => localStorage.getItem("steve-appearance"))), {
      typeSizes: { body: "xl", heading: "xl", meta: "xl", code: "xl" },
    })

    /* toggling OFF stays OFF on this device even if Hub returns reduceMotion: "开" */
    Object.assign(hub, { reduceMotion: "开" })
    await page.locator('[data-switch="reduce-motion"]').click()
    await page.waitForFunction(() => !document.documentElement.classList.contains("reduce-motion"))
    assert.equal(saved.length, 0)
    assert.deepEqual(JSON.parse(await page.evaluate(() => localStorage.getItem("steve-look"))), { reduceMotion: false })
    await page.reload()
    await page.locator('[data-switch="reduce-motion"]').waitFor()
    assert.doesNotMatch(await html(page), /reduce-motion/)
    assert.equal(await page.locator('[data-switch="reduce-motion"]').isChecked(), false)
    assert.equal(await px(page, "[data-sample-button]", "transitionDuration"), "0.12s")

    /* resetting appearance restores all four text kinds to default and clears localStorage */
    await page.locator("[data-appearance-reset]").click()
    await page.waitForFunction(() => document.documentElement.dataset.typeSizeBody === "md")
    assert.equal(await px(page, "[data-sample-body]"), "14px")
    assert.equal(await px(page, "[data-sample-heading]"), "20px")
    assert.equal(await px(page, "[data-sample-meta]"), "12px")
    assert.equal(await px(page, "[data-sample-code]"), "12.5px")
    assert.equal(await page.evaluate(() => localStorage.getItem("steve-appearance")), null)
    await ctx.close()
  }

  /* Fresh device with OS prefers-reduced-motion: reduce and empty localStorage follows OS without seeding localStorage */
  {
    const hub = { reduceMotion: "关", onboard: "1" }
    const ctx = await browser.newContext({ locale: "zh-CN", reducedMotion: "reduce", colorScheme: "light", viewport: { width: 1440, height: 900 } })
    await ctx.addInitScript(() => { localStorage.setItem("steve-lang", "zh-CN"); localStorage.setItem("steve-onboarded", "1") })
    await ctx.route((u) => u.pathname.startsWith("/api/"), async (route) => {
      const path = new URL(route.request().url()).pathname
      if (path === "/api/shell") return route.fulfill({ status: 200, contentType: "application/json", body: JSON.stringify(state(hub)) })
      return route.fulfill({ status: 404, contentType: "application/json", body: JSON.stringify({ error: "fixture" }) })
    })
    const page = await ctx.newPage()
    page.on("pageerror", (e) => errors.push(`os-reduce: ${e.message}`))
    await page.goto(base + "/test/fixtures/look.html#/settings/look")
    await page.locator('[data-switch="reduce-motion"]').waitFor()
    assert.equal(await page.locator('[data-switch="reduce-motion"]').isChecked(), true)
    assert.equal(await page.evaluate(() => localStorage.getItem("steve-look")), null)
    assert.equal(await page.evaluate(async () => (await import("/src/lib/motion.ts")).reducedMotion()), true)
    await ctx.close()
  }

  /* B3: reduceMotion is device-local, so a non-ws-owner member can toggle it and edit device font sizes locally with zero PATCH /api/settings. */
  {
    const hub = { reduceMotion: "关", onboard: "1" }, saved = []
    const ctx = await browser.newContext({ locale: "zh-CN", reducedMotion: "no-preference", colorScheme: "light", viewport: { width: 1440, height: 900 } })
    await ctx.addInitScript(() => { localStorage.setItem("steve-lang", "zh-CN"); localStorage.setItem("steve-onboarded", "1") })
    await ctx.route((u) => u.pathname.startsWith("/api/"), async (route) => {
      const r = route.request(), path = new URL(r.url()).pathname
      if (path === "/api/shell") return route.fulfill({ status: 200, contentType: "application/json", body: JSON.stringify(state(hub, "member", true)) })
      if (path === "/api/settings" && r.method() === "PATCH") { saved.push(r.postDataJSON()); return route.fulfill({ status: 403, contentType: "application/json", body: "{}" }) }
      return route.fulfill({ status: 404, contentType: "application/json", body: JSON.stringify({ error: "fixture" }) })
    })
    const page = await ctx.newPage()
    page.on("pageerror", (e) => errors.push(`member: ${e.message}`))
    await page.goto(base + "/test/fixtures/look.html#/settings/look")
    assert.equal(await page.locator("[data-reduce-motion-owner-only]").count(), 0)
    await page.locator('[data-switch="reduce-motion"]').waitFor()
    await page.locator('[data-switch="reduce-motion"]').click()
    await page.waitForFunction(() => document.documentElement.classList.contains("reduce-motion"))
    assert.deepEqual(JSON.parse(await page.evaluate(() => localStorage.getItem("steve-look"))), { reduceMotion: true })
    await page.locator('[data-type-size="body"] [data-seg="xl"]').click()
    await page.waitForFunction(() => document.documentElement.dataset.typeSizeBody === "xl")
    assert.equal(saved.length, 0)
    if (shots) await page.screenshot({ path: `${shots}/look-member-1440-light.png`, fullPage: true, animations: "disabled" })
    await ctx.close()
  }
  assert.deepEqual(errors, [])
  console.log("look settings ok")
} finally {
  await browser.close()
}
