// Vite-only fixture test: verifies per-text-kind extreme font sizes (all xl + system-mono, and asymmetric mixes)
// across sidebar, item page, session page, and 390px mobile without clipping or horizontal overflow.
import assert from "node:assert/strict"
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright")
const browser = await chromium.launch({ headless: true, ...(process.env.PLAYWRIGHT_EXECUTABLE ? { executablePath: process.env.PLAYWRIGHT_EXECUTABLE } : {}) })
const base = process.env.STEVE_TEST_WEB || "http://127.0.0.1:5197"
const NOW = Date.UTC(2026, 10, 18, 14, 0)
const errors = []

const PROFILES = [
  { name: "all-xl", appearance: { mono: "system-mono", typeSizes: { body: "xl", heading: "xl", meta: "xl", code: "xl" } }, scales: { body: 1.25, heading: 1.25, meta: 1.25, code: 1.25 } },
  { name: "asym-head-meta-code-xl", appearance: { mono: "system-mono", typeSizes: { body: "sm", heading: "xl", meta: "xl", code: "xl" } }, scales: { body: 0.875, heading: 1.25, meta: 1.25, code: 1.25 } },
  { name: "asym-body-code-xl", appearance: { mono: "system-mono", typeSizes: { body: "xl", heading: "sm", meta: "sm", code: "xl" } }, scales: { body: 1.25, heading: 0.875, meta: 0.875, code: 1.25 } },
]

async function openPage(url, { width, height = 960, dark = false, appearance, clock = false }) {
  const ctx = await browser.newContext({
    locale: "zh-CN",
    timezoneId: "UTC",
    viewport: { width, height },
    reducedMotion: "reduce",
    colorScheme: dark ? "dark" : "light",
  })
  await ctx.addInitScript((app) => {
    localStorage.setItem("steve-lang", "zh-CN")
    localStorage.setItem("steve-appearance", JSON.stringify(app))
  }, appearance)
  const page = await ctx.newPage()
  if (clock) await page.clock.setFixedTime(NOW)
  page.on("pageerror", (e) => errors.push(`${url} (${width}): ${e.message}`))
  await page.route("**/*", (route) => {
    const u = new URL(route.request().url())
    if (u.origin !== base || u.pathname.startsWith("/api/")) return route.abort("blockedbyclient")
    return route.continue()
  })
  await page.goto(base + url)
  return { ctx, page }
}

const cssVar = (page, name) => page.evaluate((v) => parseFloat(getComputedStyle(document.documentElement).getPropertyValue(v)), name)
const fontPx = (page, sel) => page.locator(sel).first().evaluate((el) => parseFloat(getComputedStyle(el).fontSize))

try {
  // 1. Sidebar at 1440px (light & dark) under all-xl and asymmetric extremes
  for (const profile of PROFILES) {
    for (const dark of [false, true]) {
      const { ctx, page } = await openPage("/test/fixtures/sidebar-versions.html", { width: 1440, dark, appearance: profile.appearance })
      await page.locator("[data-sidebar-versions]").waitFor()
      assert.equal(await cssVar(page, "--type-scale-body"), profile.scales.body, `sidebar ${profile.name} body scale`)
      assert.equal(await cssVar(page, "--type-scale-meta"), profile.scales.meta, `sidebar ${profile.name} meta scale`)
      const check = await page.evaluate(() => {
        const sb = document.querySelector('[data-sidebar="sidebar"]')
        const sbRect = sb.getBoundingClientRect()
        const clipped = []
        for (const btn of sb.querySelectorAll('[data-sidebar="menu-button"]')) {
          const r = btn.getBoundingClientRect()
          if (r.width === 0) continue
          if (btn.scrollWidth > btn.clientWidth + 1) clipped.push(btn.textContent?.trim() ?? "")
        }
        const overflowing = []
        for (const el of sb.querySelectorAll('[data-sidebar="header"], [data-sidebar="content"], [data-sidebar="footer"]')) {
          const r = el.getBoundingClientRect()
          if (r.right > sbRect.right + 1 || el.scrollWidth > el.clientWidth + 1) {
            overflowing.push({ part: el.dataset.sidebar, right: r.right, sw: el.scrollWidth, cw: el.clientWidth })
          }
        }
        return {
          pageOverflow: document.documentElement.scrollWidth > innerWidth,
          sidebarRight: sbRect.right,
          overflowing,
          clipped,
        }
      })
      assert.equal(check.pageOverflow, false, `sidebar ${profile.name} (${dark ? "dark" : "light"}): no horizontal page overflow`)
      assert.deepEqual(check.overflowing, [], `sidebar ${profile.name}: header/content/footer do not overflow`)
      assert.ok(check.sidebarRight <= 265, `sidebar ${profile.name}: width stays bounded (${check.sidebarRight})`)
      assert.deepEqual(check.clipped, [], `sidebar ${profile.name}: nav buttons not clipped`)
      await ctx.close()
    }
  }

  // 2. Item detail page at 1066px & 390px (light & dark)
  for (const profile of PROFILES) {
    for (const [width, dark] of [[1066, false], [1066, true], [390, false], [390, true]]) {
      const { ctx, page } = await openPage(`/test/fixtures/item-feed.html${dark ? "?dark" : ""}`, { width, height: 1100, dark, appearance: profile.appearance })
      await page.locator('[data-session-block="s2"]').waitFor()
      await page.locator('[data-reply="s2"]').nth(1).waitFor()
      assert.equal(await cssVar(page, "--type-scale-heading"), profile.scales.heading)
      assert.equal(await cssVar(page, "--type-scale-body"), profile.scales.body)
      assert.equal(await cssVar(page, "--type-scale-meta"), profile.scales.meta)
      assert.equal(await cssVar(page, "--type-scale-code"), profile.scales.code)
      assert.ok(Math.abs(await fontPx(page, "[data-comment] .type-body") - 14 * profile.scales.body) < 0.1, `item body font size matches ${profile.name}`)
      assert.ok(Math.abs(await fontPx(page, "[data-comment] .type-footnote") - 12 * profile.scales.meta) < 0.1, `item meta font size matches ${profile.name}`)
      const overflow = await page.evaluate((vw) => document.documentElement.scrollWidth > vw, width)
      assert.equal(overflow, false, `item page ${profile.name} at ${width}px (${dark ? "dark" : "light"}): no horizontal overflow`)
      await ctx.close()
    }
  }

  // 3. Session detail page & side panel / mobile sheet at 1440px & 390px
  for (const profile of PROFILES.slice(0, 2)) {
    for (const [width, dark] of [[1440, false], [1440, true], [390, false], [390, true]]) {
      const { ctx, page } = await openPage(`/test/fixtures/session-panel.html${dark ? "?dark" : ""}`, { width, height: 1000, dark, appearance: profile.appearance, clock: true })
      if (width >= 1024) {
        const panel = page.locator("[data-session-panel]")
        await panel.locator("[data-session-head]").waitFor()
        const panelStats = await panel.evaluate((el, vw) => {
          const r = el.getBoundingClientRect()
          return {
            pageOverflow: document.documentElement.scrollWidth > vw,
            panelRight: r.right,
            panelScrollOverflow: el.scrollWidth > el.clientWidth + 1,
          }
        }, width)
        assert.equal(panelStats.pageOverflow, false, `session page ${profile.name} at ${width}px: no horizontal overflow`)
        assert.ok(panelStats.panelRight <= width + 1, `session panel ${profile.name} stays inside viewport (${panelStats.panelRight})`)
        assert.equal(panelStats.panelScrollOverflow, false, `session panel ${profile.name} does not overflow horizontally`)
      } else {
        await page.locator("[data-session-info]").waitFor()
        assert.equal(await page.evaluate((vw) => document.documentElement.scrollWidth > vw, width), false, `session mobile ${profile.name} at ${width}px: no horizontal overflow`)
        await page.locator("[data-session-info]").click()
        const sheet = page.locator("[data-session-sheet]")
        await sheet.locator("[data-session-head]").waitFor()
        const box = await sheet.boundingBox()
        assert.ok(box && box.width <= width + 1, `session mobile sheet fits in ${width}px (${box?.width})`)
        assert.equal(await page.evaluate((vw) => document.documentElement.scrollWidth > vw, width), false, `session mobile sheet ${profile.name}: no page overflow`)
      }
      await ctx.close()
    }
  }

  assert.deepEqual(errors, [])
  console.log("type-sizes browser test passed")
} finally {
  await browser.close()
}
