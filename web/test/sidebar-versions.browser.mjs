// Vite-only fixture; external Playwright prerequisite, no API calls.
// ST-21: the bottom of the sidebar names this page's frontend and the Hub's backend, and links to 设置 · 关于.
import assert from "node:assert/strict"
import { mkdir } from "node:fs/promises"
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright")
const browser = await chromium.launch({ headless: true, ...(process.env.PLAYWRIGHT_EXECUTABLE ? { executablePath: process.env.PLAYWRIGHT_EXECUTABLE } : {}) })
const base = process.env.STEVE_TEST_WEB || "http://127.0.0.1:5197"
const shots = process.env.STEVE_TEST_SHOTS
if (shots) await mkdir(shots, { recursive: true })
const errors = []
const open = async (opts, query = "") => {
  const page = await browser.newPage({ viewport: { width: 1440, height: 900 }, reducedMotion: "reduce", ...opts })
  page.on("pageerror", (e) => errors.push(e.message))
  // no Hub behind the fixture
  await page.route((u) => u.pathname.startsWith("/api/"), (route) => route.fulfill({ status: 503, json: { error: "fixture" } }))
  await page.goto(base + "/test/fixtures/sidebar-versions.html" + query)
  const v = page.locator("[data-sidebar-versions]")
  await v.waitFor()
  return { page, v }
}
try {
  for (const theme of ["light", "dark"]) {
    const { page, v } = await open({ locale: "zh-CN", colorScheme: theme })
    assert.equal((await v.innerText()).trim(), "客户端 4d419d6a · 服务端 0.2.53")
    assert.equal(await v.getAttribute("href"), "#/settings/about")
    assert.equal(await v.getAttribute("title"), "客户端 20261105-120301-4d419d6a · 服务端 0.2.53")
    assert.equal(await page.evaluate(() => document.documentElement.classList.contains("dark")), theme === "dark")
    // readable on its background, in both themes
    const [fg, bg] = await v.evaluate((el) => {
      const rgb = (c) => c.match(/[\d.]+/g).slice(0, 3).map(Number)
      let n = el, b = "rgba(0, 0, 0, 0)"
      while (n && /rgba\(0, 0, 0, 0\)|transparent/.test(b)) { b = getComputedStyle(n).backgroundColor; n = n.parentElement }
      return [rgb(getComputedStyle(el).color), rgb(b)]
    })
    const lum = ([r, g, b]) => [r, g, b].map((c) => { c /= 255; return c <= 0.03928 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4 }).reduce((s, c, i) => s + c * [0.2126, 0.7152, 0.0722][i], 0)
    const [a, b] = [lum(fg), lum(bg)].sort((x, y) => y - x)
    assert.ok((a + 0.05) / (b + 0.05) >= 3, `contrast ${theme}: ${fg} on ${bg}`)
    if (shots) await page.screenshot({ path: `${shots}/sidebar-versions-${theme}.png`, animations: "disabled" })
    await page.close()
  }
  for (const theme of ["light", "dark"]) {
    // sidebar update notices stay clearly distinguishable from body ink (link color + underline)
    const { page } = await open({ locale: "zh-CN", colorScheme: theme }, "?hub=0.2.53&update=1.2.0&web=newer")
    const hubUp = page.locator('[data-sidebar-hub-update="1.2.0"]')
    const webUp = page.locator("[data-sidebar-web-update]")
    await hubUp.waitFor()
    await webUp.waitFor()
    const check = await page.evaluate(() => {
      const resolve = (v) => {
        const s = document.createElement("span")
        s.style.color = `var(${v})`
        document.body.appendChild(s)
        const c = getComputedStyle(s).color
        s.remove()
        return c
      }
      const inspect = (sel) => {
        const el = document.querySelector(sel)
        const textEl = el.querySelector("span:not([aria-hidden])") ?? el
        return { color: getComputedStyle(el).color, textColor: getComputedStyle(textEl).color, deco: getComputedStyle(textEl).textDecorationLine }
      }
      return { blue: resolve("--blue"), fg: resolve("--foreground"), hub: inspect('[data-sidebar-hub-update="1.2.0"]'), web: inspect("[data-sidebar-web-update]") }
    })
    assert.notEqual(check.blue, check.fg, `${theme}: link color differs from body ink`)
    assert.equal(check.hub.color, check.blue, `${theme}: hub update uses link color`)
    assert.equal(check.hub.textColor, check.blue, `${theme}: hub update text uses link color`)
    assert.equal(check.hub.deco, "underline", `${theme}: hub update label is underlined`)
    assert.equal(check.web.color, check.blue, `${theme}: web update uses link color`)
    assert.equal(check.web.deco, "underline", `${theme}: web update is underlined`)
    await page.close()
  }
  {
    const { page, v } = await open({ locale: "en", colorScheme: "light" })
    await page.waitForFunction(() => document.documentElement.lang === "en")
    assert.equal((await v.innerText()).trim(), "Frontend 4d419d6a · Backend 0.2.53")
    await page.close()
  }
  {
    // not known yet: says so instead of an empty name
    const { page, v } = await open({ locale: "zh-CN" }, "?hub=")
    assert.equal((await v.innerText()).trim(), "客户端 4d419d6a · 服务端 …")
    assert.equal(await v.getAttribute("title"), "客户端 20261105-120301-4d419d6a · 服务端 正在获取…")
    await page.close()
  }
  {
    const commit = "afdc761960000000000000000000000000000000"
    // release build with commit but no build channel renders unchanged
    const { page: zhRel, v: vZhRel } = await open({ locale: "zh-CN", colorScheme: "light" }, `?hub=0.24.2&commit=${commit}`)
    assert.equal((await vZhRel.innerText()).trim(), "客户端 4d419d6a · 服务端 0.24.2")
    assert.equal(await vZhRel.getAttribute("data-build-channel"), null)
    await zhRel.close()

    const { page: enRel, v: vEnRel } = await open({ locale: "en", colorScheme: "light" }, `?hub=0.24.2&commit=${commit}`)
    await enRel.waitForFunction(() => document.documentElement.lang === "en")
    assert.equal((await vEnRel.innerText()).trim(), "Frontend 4d419d6a · Backend 0.24.2")
    assert.equal(await vEnRel.getAttribute("data-build-channel"), null)
    await enRel.close()

    // pre-online build renders stacked so (pre-online @ <sha>) stays completely visible in the 16rem sidebar
    const { page: zhPre, v: vZhPre } = await open({ locale: "zh-CN", colorScheme: "light" }, `?hub=0.24.2&channel=pre-online&commit=${commit}`)
    assert.equal(await vZhPre.getAttribute("data-build-channel"), "pre-online")
    assert.deepEqual((await vZhPre.innerText()).trim().split("\n").map((s) => s.trim()), ["客户端 4d419d6a", "服务端 0.24.2 (pre-online @ afdc7619)"])
    assert.equal(await vZhPre.getAttribute("title"), `客户端 20261105-120301-4d419d6a · 服务端 0.24.2 (pre-online @ ${commit})`)
    const overflowZh = await vZhPre.evaluate((el) => el.scrollWidth > el.clientWidth + 1)
    assert.equal(overflowZh, false, "stacked zh-CN pre-online label fits within sidebar width")
    await zhPre.close()

    const { page: enPre, v: vEnPre } = await open({ locale: "en", colorScheme: "light" }, `?hub=0.24.2&channel=pre-online&commit=${commit}`)
    await enPre.waitForFunction(() => document.documentElement.lang === "en")
    assert.equal(await vEnPre.getAttribute("data-build-channel"), "pre-online")
    assert.deepEqual((await vEnPre.innerText()).trim().split("\n").map((s) => s.trim()), ["Frontend 4d419d6a", "Backend 0.24.2 (pre-online @ afdc7619)"])
    assert.equal(await vEnPre.getAttribute("title"), `Frontend 20261105-120301-4d419d6a · Backend 0.24.2 (pre-online @ ${commit})`)
    const overflowEn = await vEnPre.evaluate((el) => el.scrollWidth > el.clientWidth + 1)
    assert.equal(overflowEn, false, "stacked en pre-online label fits within sidebar width")
    await enPre.close()
  }
  for (const height of [700, 900]) {
    // a short window: the groups scroll between header and footer, and every entry can be brought into view above the footer
    const { page } = await open({ locale: "zh-CN", viewport: { width: 1066, height } })
    const nav = page.locator("[data-sidebar-nav]")
    const hidden = await nav.evaluate((el) => {
      const foot = el.parentElement.querySelector("[data-slot=sidebar-footer]").getBoundingClientRect().top
      return [...el.querySelectorAll("[data-nav]")].filter((a) => { a.scrollIntoView({ block: "nearest" }); const r = a.getBoundingClientRect(), b = el.getBoundingClientRect(); return r.top < b.top - 0.5 || r.bottom > Math.min(b.bottom, foot) + 0.5 }).map((a) => a.dataset.nav)
    })
    assert.deepEqual(hidden, [], `entries out of reach at 1066×${height}`)
    // the fade follows the scroll event, a render later
    if (height === 700) await page.waitForFunction(() => /start/.test(document.querySelector("[data-sidebar-nav]")?.getAttribute("data-more") ?? ""), null, { timeout: 5000 })
      .catch(() => assert.fail("the scrolled groups show there is more above"))
    await page.close()
  }
  {
    // App Shell: the account at the bottom holds the places that were icons there; the head's button folds the sidebar
    const { page } = await open({ locale: "zh-CN" })
    const account = page.locator("[data-account]")
    assert.equal((await account.innerText()).trim(), "当前用户", "before /me answers the row says 当前用户, not to be read as 账号")
    await account.click()
    const menu = page.locator("[data-account-menu]")
    await menu.waitFor()
    assert.deepEqual(await menu.locator("[role=menuitem]").evaluateAll((xs) => xs.map((x) => x.dataset.nav ?? (x.hasAttribute("data-account-sign-out") ? "sign-out" : ""))), ["contacts/me", "devices", "accounts", "settings", "sign-out"])
    await menu.locator('[data-nav="settings"]').click()
    await page.waitForFunction(() => location.hash === "#/settings")
    await menu.waitFor({ state: "detached" })
    const side = page.locator("[data-slot=sidebar]")
    assert.equal(await side.getAttribute("data-state"), "expanded")
    await page.locator("[data-sidebar-toggle]").click()
    await page.waitForFunction(() => document.querySelector("[data-slot=sidebar]")?.getAttribute("data-state") === "collapsed")
    // in the rail the button lies over Steve's mark until the head is hovered, then brings the sidebar back
    await page.locator("[data-sidebar-head]").hover()
    await page.locator("[data-sidebar-toggle]").click()
    await page.waitForFunction(() => document.querySelector("[data-slot=sidebar]")?.getAttribute("data-state") === "expanded")
    await page.keyboard.press("ControlOrMeta+b")
    await page.waitForFunction(() => document.querySelector("[data-slot=sidebar]")?.getAttribute("data-state") === "collapsed")
    await page.close()
  }
  assert.deepEqual(errors, [])
  console.log(JSON.stringify({ passed: true, scenarios: ["light/dark", "frontend by commit, backend by version", "links to 设置 · 关于", "en", "backend not known yet", "every entry reachable at 1066×700/900", "account menu places", "fold to the rail and back, ⌘B"] }))
} finally { await browser.close() }
