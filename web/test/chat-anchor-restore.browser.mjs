// Regression coverage for reading-position anchor restoration across reloads (#1074):
// programmatic/external scrolls during restore and upward user scrolls before show()/fillTo()
// must cancel restoration rather than snapping back, while idle and bottom reloads preserve behavior.
import assert from "node:assert/strict"
import { created, olderMessagePage, olderMessages } from "./fixtures/chat-history-data.ts"
import { pageResponse } from "./fixtures/wire-views.ts"
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright")
const browser = await chromium.launch({
  headless: true,
  ...(process.env.PLAYWRIGHT_EXECUTABLE ? { executablePath: process.env.PLAYWRIGHT_EXECUTABLE } : {}),
})
const base = process.env.STEVE_TEST_WEB || "http://127.0.0.1:5197"
const hub = olderMessages()
const errors = []
const failures = []
const withTimeout = (promise, ms, label) =>
  Promise.race([
    promise,
    new Promise((_, reject) => setTimeout(() => reject(new Error(`Timeout after ${ms}ms waiting for ${label}`)), ms)),
  ])

const waitFramesAndMs = (page, minMs = 250, minFrames = 6) =>
  page.evaluate(
    ({ minMs, minFrames }) =>
      new Promise((resolve) => {
        const start = performance.now()
        let frames = 0
        const step = () => {
          frames++
          if (performance.now() - start >= minMs && frames >= minFrames) resolve()
          else requestAnimationFrame(step)
        }
        requestAnimationFrame(step)
      }),
    { minMs, minFrames },
  )

const waitForAnchor = async (scroller, { id, off }, tolerance = 6) => {
  const aligned = await scroller.evaluate(
    async (el, { id, off, tolerance }) => {
      const deadline = performance.now() + 5000
      let since
      while (performance.now() < deadline) {
        const now = await new Promise(requestAnimationFrame)
        const row = el.querySelector(`[data-msg="${id}"]`)
        if (row && Math.abs(row.getBoundingClientRect().top - el.getBoundingClientRect().top - off) <= tolerance) {
          since ??= now
          if (now - since >= 150) return true
        } else {
          since = undefined
        }
      }
      return false
    },
    { id, off, tolerance },
  )
  assert.ok(aligned, `expected anchor ${id} to settle near offset ${off}`)
}

const waitForBottom = async (scroller) => {
  const settled = await scroller.evaluate(async (el) => {
    const deadline = performance.now() + 5000
    let since
    while (performance.now() < deadline) {
      const now = await new Promise(requestAnimationFrame)
      if (el.scrollHeight - el.scrollTop - el.clientHeight < 2) {
        since ??= now
        if (now - since >= 150) return true
      } else {
        since = undefined
      }
    }
    return false
  })
  assert.ok(settled, "expected chat scroller to stay pinned at bottom")
}

// Seed localStorage on a clean same-origin placeholder route so unloading an earlier stuck=true
// ChatView does not overwrite steve:read:v1:ws-history in its `pagehide` handler.
async function openSeededFixture({ pos, holdFirstPage = false, serveOlder = false, beforeGoto } = {}) {
  const page = await browser.newPage({
    locale: "zh-CN",
    viewport: { width: 1280, height: 820 },
    reducedMotion: "reduce",
  })
  page.setDefaultTimeout(8000)
  page.on("pageerror", (e) => errors.push(e.message))
  let pageReqs = 0
  let completedPages = 0
  const firstPageStarted = Promise.withResolvers()
  const firstPageGate = Promise.withResolvers()
  if (!holdFirstPage) firstPageGate.resolve()

  await page.route(base + "/__seed__", (route) =>
    route.fulfill({ status: 200, contentType: "text/html", body: "<!doctype html><html><body>seed</body></html>" }),
  )
  await page.route("**/api/**", async (route) => {
    const u = new URL(route.request().url())
    if (!u.pathname.startsWith("/api/")) return route.continue()
    if (u.pathname === "/api/views/page" && u.searchParams.get("kind") === "message") {
      pageReqs++
      if (pageReqs === 1) firstPageStarted.resolve()
      if (holdFirstPage && pageReqs === 1) await firstPageGate.promise
      const before = Number(u.searchParams.get("before")?.split(":")[0] ?? Infinity)
      const body = serveOlder ? olderMessagePage(hub, before) : pageResponse([], 0, null)
      completedPages++
      return route.fulfill({ json: body })
    }
    if (u.pathname === "/api/conversations") {
      return route.fulfill({ json: { conversations: [], has_more: false, next_offset: null, total: 0 } })
    }
    return route.fulfill({ status: 404, json: {} })
  })

  await page.goto(base + "/__seed__", { waitUntil: "domcontentloaded" })
  await page.evaluate((value) => {
    localStorage.clear()
    if (value) localStorage.setItem("steve:read:v1:ws-history", JSON.stringify(value))
  }, pos)
  if (beforeGoto) await beforeGoto(page)

  const navigatePromise = withTimeout(
    page.goto(base + "/test/fixtures/chat-history.html", { waitUntil: "domcontentloaded" }),
    8000,
    "chat-history goto",
  )
  return {
    page,
    scroller: page.locator("[data-chat-scroll]"),
    navigatePromise,
    firstPageStarted: firstPageStarted.promise,
    releaseFirstPage: () => firstPageGate.resolve(),
    completedPages: () => completedPages,
  }
}

async function check(name, fn) {
  console.log("START", name)
  try {
    await fn()
    console.log("PASS", name)
  } catch (err) {
    failures.push({ name, error: String(err?.stack || err) })
    console.error("FAIL", name + ":", err?.message || err)
  }
}

try {
  // 1. Programmatic scrollTop = 0 during preserveAnchor's 150ms loop must cancel restore.
  await check("programmatic-scroll-zero-during-restore", async () => {
    const { page, scroller, navigatePromise } = await openSeededFixture({
      pos: { bottom: false, id: "w420", created: created(420), offset: -24 },
      beforeGoto: (p) =>
        p.addInitScript(() => {
          document.addEventListener(
            "scroll",
            (e) => {
              const el = e.target
              if (!(el instanceof Element) || !el.matches("[data-chat-scroll]")) return
              if (window.__didProgrammaticZero || el.scrollTop <= 200) return
              window.__restorePeakTop = el.scrollTop
              window.__didProgrammaticZero = true
              el.scrollTop = 0
            },
            true,
          )
        }),
    })
    try {
      await navigatePromise
      await page.waitForFunction(() => window.__didProgrammaticZero === true)
      await waitFramesAndMs(page, 250, 6)
      const state = await scroller.evaluate((el) => ({
        peak: window.__restorePeakTop ?? 0,
        scrollTop: el.scrollTop,
      }))
      assert.ok(state.peak > 200, `expected restore to scroll above 200 before override, got ${state.peak}`)
      assert.ok(state.scrollTop <= 2, `programmatic scrollTop = 0 was pulled back to ${state.scrollTop}`)
      await page.locator('[data-msg="w300"]').waitFor({ state: "visible" })
    } finally {
      await page.close()
    }
  })

  // 2. Nonzero programmatic scroll (modeling overlay scrollbar drag outside gutter) must cancel restore.
  await check("programmatic-scroll-mid-during-restore", async () => {
    const { page, scroller, navigatePromise } = await openSeededFixture({
      pos: { bottom: false, id: "w420", created: created(420), offset: -24 },
      beforeGoto: (p) =>
        p.addInitScript(() => {
          document.addEventListener(
            "scroll",
            (e) => {
              const el = e.target
              if (!(el instanceof Element) || !el.matches("[data-chat-scroll]")) return
              if (window.__didProgrammaticMid || el.scrollTop <= 500) return
              window.__restorePeakTop = el.scrollTop
              window.__didProgrammaticMid = true
              el.scrollTop = 180
            },
            true,
          )
        }),
    })
    try {
      await navigatePromise
      await page.waitForFunction(() => window.__didProgrammaticMid === true)
      await waitFramesAndMs(page, 250, 6)
      const state = await scroller.evaluate((el) => ({
        peak: window.__restorePeakTop ?? 0,
        scrollTop: el.scrollTop,
      }))
      assert.ok(state.peak > 500, `expected restore peak > 500, got ${state.peak}`)
      assert.ok(
        Math.abs(state.scrollTop - 180) <= 2,
        `expected scrollTop to stay near 180 without snapping back to ${state.peak}, got ${state.scrollTop}`,
      )
    } finally {
      await page.close()
    }
  })

  // 3. Upward WheelEvent arriving before rAF(show) runs must prevent show() from restoring anchor.
  await check("wheel-up-before-raf-show", async () => {
    const { page, scroller, navigatePromise } = await openSeededFixture({
      pos: { bottom: false, id: "w420", created: created(420), offset: -24 },
      beforeGoto: (p) =>
        p.addInitScript(() => {
          const origRaf = window.requestAnimationFrame.bind(window)
          window.requestAnimationFrame = (cb) =>
            origRaf((ts) => {
              const el = document.querySelector("[data-chat-scroll]")
              if (
                el &&
                !window.__preShowWheelDispatched &&
                el.querySelector("[data-msg]") &&
                el.scrollTop === 0 &&
                !document.querySelector("[data-jump-bar]")
              ) {
                window.__preShowWheelDispatched = true
                el.dispatchEvent(new WheelEvent("wheel", { deltaY: -400 }))
              }
              return cb(ts)
            })
        }),
    })
    try {
      await navigatePromise
      await page.waitForFunction(() => window.__preShowWheelDispatched === true)
      await waitFramesAndMs(page, 250, 6)
      const scrollTop = await scroller.evaluate((el) => el.scrollTop)
      assert.ok(scrollTop <= 2, `pre-show upward wheel should keep scrollTop near 0, got ${scrollTop}`)
      assert.equal(await page.locator("[data-jump-bar]").count(), 0, "pre-show upward wheel must suppress jump bar")
      await page.locator('[data-msg="w300"]').waitFor({ state: "visible" })
    } finally {
      await page.close()
    }
  })

  // 4. Upward mouse wheel while async fillTo() is fetching older pages must cancel restore when fillTo resolves.
  await check("wheel-up-during-fillTo-restore", async () => {
    const { page, scroller, navigatePromise, firstPageStarted, releaseFirstPage, completedPages } =
      await openSeededFixture({
        pos: { bottom: false, id: "o150", created: created(150), offset: -12 },
        holdFirstPage: true,
        serveOlder: true,
      })
    try {
      await navigatePromise
      await withTimeout(firstPageStarted, 8000, "firstPageStarted")
      await page.locator('[data-msg="w300"]').waitFor({ state: "attached" })
      await page.mouse.move(640, 400)
      await page.mouse.wheel(0, -400)
      await page.evaluate(() => new Promise((r) => requestAnimationFrame(r)))
      releaseFirstPage()
      await page.waitForFunction(() => !!document.querySelector('[data-msg="o299"]'))
      const deadline = Date.now() + 5000
      while (completedPages() < 2 && Date.now() < deadline) {
        await page.evaluate(() => new Promise((r) => requestAnimationFrame(r)))
      }
      assert.ok(completedPages() >= 2, `expected fillTo to fetch >=2 older pages, got ${completedPages()}`)
      await waitFramesAndMs(page, 250, 6)
      assert.equal(await page.locator("[data-jump-bar]").count(), 0, "user scroll during fillTo must suppress jump bar")
      assert.equal(await page.locator('[data-msg="o150"]').count(), 0, "user scroll during fillTo must not jump to o150")
      const w300InView = await scroller.evaluate((el) => {
        const box = el.getBoundingClientRect()
        const msg = el.querySelector('[data-msg="w300"]')
        if (!msg) return false
        const r = msg.getBoundingClientRect()
        return r.bottom > box.top && r.top < box.bottom
      })
      assert.ok(w300InView, "expected w300 to remain in viewport after fillTo completes")
    } finally {
      releaseFirstPage()
      await page.close()
    }
  })

  // 5. Idle reload still restores the saved non-bottom reading anchor.
  await check("idle-reload-restores-saved-anchor", async () => {
    const { page, scroller, navigatePromise } = await openSeededFixture({
      pos: { bottom: false, id: "w420", created: created(420), offset: -24 },
    })
    try {
      await navigatePromise
      await page.locator("[data-jump-bar]").waitFor({ state: "visible" })
      await waitForAnchor(scroller, { id: "w420", off: -24 }, 6)
      const state = await scroller.evaluate((el) => ({
        scrollTop: el.scrollTop,
        atBottom: el.scrollHeight - el.scrollTop - el.clientHeight < 2,
      }))
      assert.ok(state.scrollTop > 200, `expected idle restore scrollTop > 200, got ${state.scrollTop}`)
      assert.equal(state.atBottom, false, "idle anchor restore should not snap to bottom")
    } finally {
      await page.close()
    }
  })

  // 6. Reload with { bottom: true } stays pinned to bottom and continues following new replies.
  await check("bottom-reload-stays-stuck-and-follows-new-reply", async () => {
    const { page, scroller, navigatePromise } = await openSeededFixture({
      pos: { bottom: true },
    })
    try {
      await navigatePromise
      await page.locator('[data-msg="w499"]').waitFor({ state: "visible" })
      await waitForBottom(scroller)
      assert.equal(await page.locator("[data-jump-bar]").count(), 0)
      await page.reload({ waitUntil: "domcontentloaded" })
      await page.locator('[data-msg="w499"]').waitFor({ state: "visible" })
      await waitForBottom(scroller)
      await page.evaluate(() => window.dispatchEvent(new Event("fixture-reply")))
      await page.locator('[data-msg="reply-1"]').waitFor({ state: "visible" })
      await waitForBottom(scroller)
    } finally {
      await page.close()
    }
  })

  assert.deepEqual(errors, [])
  assert.equal(failures.length, 0, failures.map((f) => `${f.name}: ${f.error}`).join("\n\n"))
  console.log(JSON.stringify({ passed: true, scenarios: 6 }))
} finally {
  await browser.close()
}
