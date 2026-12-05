// Vite-only fixture; external Playwright prerequisite, no API calls.
// Phase 1 A1 + ST-21: Web & Hub versions and update notices live inside the Account menu (linking to 设置 · 关于),
// using Appendix E naming (网页 / Hub in zh-CN, Web / Hub in en); footer hosts standalone 设置 (⌘,) + Account.
import assert from "node:assert/strict"
import { mkdir } from "node:fs/promises"
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright")
const browser = await chromium.launch({ headless: true, ...(process.env.PLAYWRIGHT_EXECUTABLE ? { executablePath: process.env.PLAYWRIGHT_EXECUTABLE } : {}) })
const base = process.env.STEVE_TEST_WEB || "http://127.0.0.1:5197"
const shots = process.env.STEVE_TEST_SHOTS
if (shots) await mkdir(shots, { recursive: true })
const errors = []
const open = async (opts, query = "", { openMenu = true } = {}) => {
  const page = await browser.newPage({ viewport: { width: 1440, height: 900 }, reducedMotion: "reduce", ...opts })
  page.on("pageerror", (e) => errors.push(e.message))
  await page.route((u) => u.pathname.startsWith("/api/"), (route) => route.fulfill({ status: 503, json: { error: "fixture" } }))
  await page.goto(base + "/test/fixtures/sidebar-versions.html" + query)
  const account = page.locator("[data-account]")
  await account.waitFor()
  let v = page.locator("[data-sidebar-versions]")
  if (openMenu) {
    await account.click()
    await page.locator("[data-account-menu]").waitFor()
    await v.waitFor()
  }
  return { page, v, account }
}
try {
  for (const theme of ["light", "dark"]) {
    const { page, v } = await open({ locale: "zh-CN", colorScheme: theme })
    assert.equal((await v.innerText()).trim(), "网页 4d419d6a · Hub 0.2.53")
    assert.equal(await v.getAttribute("title"), "网页 20261105-120301-4d419d6a · Hub 0.2.53")
    assert.equal(await page.evaluate(() => document.documentElement.classList.contains("dark")), theme === "dark")
    // readable on its menu surface, in both themes
    const [fg, bg] = await v.evaluate((el) => {
      const rgb = (c) => c.match(/[\d.]+/g).slice(0, 3).map(Number)
      let n = el, b = "rgba(0, 0, 0, 0)"
      while (n && /rgba\(0, 0, 0, 0\)|transparent/.test(b)) { b = getComputedStyle(n).backgroundColor; n = n.parentElement }
      return [rgb(getComputedStyle(el).color), rgb(b)]
    })
    const lum = ([r, g, b]) => [r, g, b].map((c) => { c /= 255; return c <= 0.03928 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4 }).reduce((s, c, i) => s + c * [0.2126, 0.7152, 0.0722][i], 0)
    const [a, b] = [lum(fg), lum(bg)].sort((x, y) => y - x)
    assert.ok((a + 0.05) / (b + 0.05) >= 3, `contrast ${theme}: ${fg} on ${bg}`)
    // clicking the version row routes to 设置 · 关于
    await page.locator("[data-account-versions]").click()
    await page.waitForFunction(() => location.hash === "#/settings/about")
    if (shots) await page.screenshot({ path: `${shots}/sidebar-versions-${theme}.png`, animations: "disabled" })
    await page.close()
  }
  for (const theme of ["light", "dark"]) {
    // update notices stay clearly distinguishable from body ink (blue link color + underline) and put a blue dot on 设置
    const { page } = await open({ locale: "zh-CN", colorScheme: theme }, "?hub=0.2.53&update=1.2.0&web=newer")
    assert.equal(await page.locator("[data-sidebar-settings-dot]").count(), 1, `${theme}: owner sees blue update dot on 设置`)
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
    assert.equal((await v.innerText()).trim(), "Web 4d419d6a · Hub 0.2.53")
    await page.close()
  }
  {
    // not known yet: says so instead of an empty name
    const { page, v } = await open({ locale: "zh-CN" }, "?hub=")
    assert.equal((await v.innerText()).trim(), "网页 4d419d6a · Hub …")
    assert.equal(await v.getAttribute("title"), "网页 20261105-120301-4d419d6a · Hub 正在获取…")
    await page.close()
  }
  {
    const commit = "afdc761960000000000000000000000000000000"
    const { page: zhRel, v: vZhRel } = await open({ locale: "zh-CN", colorScheme: "light" }, `?hub=0.24.2&commit=${commit}`)
    assert.equal((await vZhRel.innerText()).trim(), "网页 4d419d6a · Hub 0.24.2")
    assert.equal(await vZhRel.getAttribute("data-build-channel"), null)
    await zhRel.close()

    const { page: enRel, v: vEnRel } = await open({ locale: "en", colorScheme: "light" }, `?hub=0.24.2&commit=${commit}`)
    await enRel.waitForFunction(() => document.documentElement.lang === "en")
    assert.equal((await vEnRel.innerText()).trim(), "Web 4d419d6a · Hub 0.24.2")
    assert.equal(await vEnRel.getAttribute("data-build-channel"), null)
    await enRel.close()

    // pre-online build renders stacked so (pre-online @ <sha>) stays completely visible in the Account menu
    const { page: zhPre, v: vZhPre } = await open({ locale: "zh-CN", colorScheme: "light" }, `?hub=0.24.2&channel=pre-online&commit=${commit}`)
    assert.equal(await vZhPre.getAttribute("data-build-channel"), "pre-online")
    assert.deepEqual((await vZhPre.innerText()).trim().split("\n").map((s) => s.trim()), ["网页 4d419d6a", "Hub 0.24.2 (pre-online @ afdc7619)"])
    assert.equal(await vZhPre.getAttribute("title"), `网页 20261105-120301-4d419d6a · Hub 0.24.2 (pre-online @ ${commit})`)
    const overflowZh = await vZhPre.evaluate((el) => el.scrollWidth > el.clientWidth + 1)
    assert.equal(overflowZh, false, "stacked zh-CN pre-online label fits within Account menu width")
    await zhPre.close()

    const { page: enPre, v: vEnPre } = await open({ locale: "en", colorScheme: "light" }, `?hub=0.24.2&channel=pre-online&commit=${commit}`)
    await enPre.waitForFunction(() => document.documentElement.lang === "en")
    assert.equal(await vEnPre.getAttribute("data-build-channel"), "pre-online")
    assert.deepEqual((await vEnPre.innerText()).trim().split("\n").map((s) => s.trim()), ["Web 4d419d6a", "Hub 0.24.2 (pre-online @ afdc7619)"])
    assert.equal(await vEnPre.getAttribute("title"), `Web 20261105-120301-4d419d6a · Hub 0.24.2 (pre-online @ ${commit})`)
    const overflowEn = await vEnPre.evaluate((el) => el.scrollWidth > el.clientWidth + 1)
    assert.equal(overflowEn, false, "stacked en pre-online label fits within Account menu width")
    await enPre.close()
  }
  for (const height of [640, 900]) {
    // a short window: the groups scroll between header and footer, and every entry can be brought into view above the footer
    const { page } = await open({ locale: "zh-CN", viewport: { width: 1066, height } }, "", { openMenu: false })
    const nav = page.locator("[data-sidebar-nav]")
    const hidden = await nav.evaluate((el) => {
      const foot = el.parentElement.querySelector("[data-slot=sidebar-footer]").getBoundingClientRect().top
      return [...el.querySelectorAll("[data-nav]")].filter((a) => { a.scrollIntoView({ block: "nearest" }); const r = a.getBoundingClientRect(), b = el.getBoundingClientRect(); return r.top < b.top - 0.5 || r.bottom > Math.min(b.bottom, foot) + 0.5 }).map((a) => a.dataset.nav)
    })
    assert.deepEqual(hidden, [], `entries out of reach at 1066×${height}`)
    if (height === 640) await page.waitForFunction(() => /start/.test(document.querySelector("[data-sidebar-nav]")?.getAttribute("data-more") ?? ""), null, { timeout: 5000 })
      .catch(() => assert.fail("the scrolled groups show there is more above"))
    await page.close()
  }
  {
    // Account menu items match menus-1512.png; footer hosts standalone 设置 + fold-to-rail persists across reload
    const { page, account } = await open({ locale: "zh-CN" }, "", { openMenu: false })
    assert.equal((await account.innerText()).trim(), "当前用户", "before /me answers the row says 当前用户, not to be read as 账号")
    await account.click()
    const menu = page.locator("[data-account-menu]")
    await menu.waitFor()
    assert.deepEqual(
      await menu.locator("[role=menuitem]").evaluateAll((xs) => xs.map((x) =>
        x.dataset.nav
        ?? (x.hasAttribute("data-account-shortcuts") ? "shortcuts"
          : x.hasAttribute("data-account-sign-out") ? "sign-out"
          : x.hasAttribute("data-account-versions") ? "versions" : ""),
      )),
      ["settings/profile", "publications", "settings", "shortcuts", "sign-out", "versions"],
    )
    assert.equal(await menu.locator("[data-account-theme]").count(), 1, "inline appearance switch lives inside Account menu")
    await menu.locator('[data-nav="settings"]').click()
    await page.waitForFunction(() => location.hash === "#/settings")
    await menu.waitFor({ state: "detached" })
    const side = page.locator("[data-slot=sidebar]")
    assert.equal(await side.getAttribute("data-state"), "expanded")
    await page.locator("[data-sidebar-toggle]").click()
    await page.waitForFunction(() => document.querySelector("[data-slot=sidebar]")?.getAttribute("data-state") === "collapsed")
    // reload remembers collapsed icon rail via sidebar_state cookie
    await page.reload()
    await page.locator("[data-slot=sidebar]").waitFor()
    assert.equal(await page.locator("[data-slot=sidebar]").getAttribute("data-state"), "collapsed")
    await page.locator("[data-sidebar-head]").hover()
    await page.locator("[data-sidebar-toggle]").click()
    await page.waitForFunction(() => document.querySelector("[data-slot=sidebar]")?.getAttribute("data-state") === "expanded")
    await page.keyboard.press("ControlOrMeta+b")
    await page.waitForFunction(() => document.querySelector("[data-slot=sidebar]")?.getAttribute("data-state") === "collapsed")
    await page.close()
  }
  assert.deepEqual(errors, [])
  console.log(JSON.stringify({ passed: true, scenarios: ["light/dark", "Web/Hub labels in Account menu", "links to 设置 · 关于", "en", "Hub version not known yet", "pre-online stacked", "every entry reachable at 1066×640/900", "account menu items + inline theme", "fold to rail + reload persistence + ⌘B"] }))
} finally { await browser.close() }
