import assert from "node:assert/strict"
import { mkdir, readFile, writeFile } from "node:fs/promises"
import { tmpdir } from "node:os"
import { resolve } from "node:path"
import { createWebServerSupervisor } from "../../support/web-server-supervisor.mjs"

const OUT_DIR = process.env.PROTO_FILES_OUT_DIR || resolve(tmpdir(), "item-files-prototype-screenshots")
const STATIC_BASE = process.env.PROTO_FILES_STATIC_BASE || ""
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright")

async function waitSettle(page, ms = 350) {
  await page.evaluate(() => document.fonts?.ready)
  await page.waitForTimeout(ms)
}

async function openMockedPage(browser, base, urlPath, { width = 1280, height = 800, dark = false } = {}) {
  const page = await browser.newPage({
    locale: "zh-CN",
    viewport: { width, height },
    deviceScaleFactor: 2,
    colorScheme: dark ? "dark" : "light",
  })
  const pageErrors = []
  const consoleErrors = []
  const badApi = []
  page.on("pageerror", (err) => pageErrors.push(err.message))
  page.on("console", (msg) => {
    if (msg.type() === "error") consoleErrors.push(msg.text())
  })
  await page.route("**/*", (route) => {
    const reqUrl = route.request().url()
    if (reqUrl.startsWith("data:") || reqUrl.startsWith("blob:") || reqUrl.startsWith("about:")) {
      return route.continue()
    }
    const u = new URL(reqUrl)
    if (u.origin !== new URL(base).origin) {
      badApi.push(reqUrl)
      return route.abort("blockedbyclient")
    }
    if (u.pathname.startsWith("/api/")) {
      badApi.push(reqUrl)
      return route.abort("blockedbyclient")
    }
    return route.continue()
  })
  await page.goto(`${base}${urlPath}`)
  return { page, pageErrors, consoleErrors, badApi }
}

async function assertCleanPage(ctx, label) {
  assert.deepEqual(ctx.pageErrors, [], `${label}: pageerrors: ${ctx.pageErrors.join("; ")}`)
  assert.deepEqual(ctx.consoleErrors, [], `${label}: consoleErrors: ${ctx.consoleErrors.join("; ")}`)
  assert.deepEqual(ctx.badApi, [], `${label}: unexpected external/api calls: ${ctx.badApi.join("; ")}`)
  const overflow = await ctx.page.evaluate(() => document.documentElement.scrollWidth > window.innerWidth)
  assert.equal(overflow, false, `${label}: horizontal overflow detected`)
}

async function runInteractiveChecks(browser, base) {
  const ctx = await openMockedPage(browser, base, "/test/fixtures/item-files-prototype.html?mode=overview&scenario=git", {
    width: 1280,
    height: 800,
    dark: false,
  })
  const { page } = ctx
  try {
    await page.locator('[data-title]').waitFor()
    await page.locator('[data-now]').waitFor()
    await page.locator('[data-worklog]').waitFor()
    await page.locator('[data-summary-rail]').waitFor()
    await page.locator('[data-sidebar-nav]').waitFor()
    await page.locator('[data-item-usage]').waitFor()
    await waitSettle(page)

    // 1. Switch Overview -> Files via real header Segmented switch
    await page.locator('[data-seg="files"]').click()
    await page.locator('[data-files-workspace="git"]').waitFor()
    await page.locator('[data-slot="sidebar"][data-state="collapsed"]').waitFor()
    await page.locator('[data-files-live-bar]').waitFor()
    assert.equal(await page.locator('[data-bottom-status]').count(), 0, "must have no bottom status bar")

    // 2. Toggle tree filter Changed <-> All, and filter by session #2
    await page.locator('[data-seg="all"]').click()
    await page.locator('[data-tree-file="Cargo.toml"]').waitFor()
    await page.locator('[data-seg="changed"]').click()
    assert.equal(await page.locator('[data-tree-file="Cargo.toml"]').count(), 0)

    await page.locator('[data-filter-session="ses_a2"]').click()
    await page.locator('[data-session-filter-pill]').waitFor()
    assert.equal(await page.locator('[data-tree-file="src/limiter/tests/window_test.rs"]').count(), 0)
    await page.locator('[data-tree-file="src/limiter/legacy_counter.rs"]').waitFor()
    await page.locator('[data-session-filter-pill] button').click()
    await page.locator('[data-tree-file="src/limiter/tests/window_test.rs"]').waitFor()

    // 3. Single-click opens italic preview tab; double-click pins it
    await page.locator('[data-tree-file="src/limiter/store.rs"]').click()
    await page.locator('[data-editor-tab="file:src/limiter/store.rs"][data-preview-tab="true"]').waitFor()
    await page.locator('[data-tree-file="src/limiter/store.rs"]').dblclick()
    await page.locator('[data-editor-tab="file:src/limiter/store.rs"][data-preview-tab="false"]').waitFor()

    // 4. Split two sessions side-by-side
    await page.locator('[data-split-session="ses_a1"]').click()
    await page.locator('[data-embedded-session="ses_a2"]').waitFor()
    await page.locator('[data-embedded-session="ses_a1"]').waitFor()
    await page.locator('[data-embedded-session="ses_a1"] [data-transcript="ses_a1"]').waitFor()
    await page.locator('[data-embedded-session="ses_a1"] [data-composer="session-ses_a1"]').waitFor()

    // 5. Open window.rs, quote lines into real Composer, send message into real Transcript
    await page.locator('[data-tree-file="src/limiter/window.rs"]').click()
    await page.locator('[data-file-viewer="src/limiter/window.rs"]').waitFor()
    await page.locator('[data-quote-to-session="ses_a2"]').click()
    await page.locator('[data-composer-ref="src/limiter/window.rs:40-44"]').waitFor()

    const ta = page.locator('[data-composer="session-ses_a2"] textarea')
    await ta.fill("请顺便补一条单测验证限流返回")
    await ta.press("Enter")
    await page.locator('[data-transcript="ses_a2"]').getByText("[src/limiter/window.rs:40-44] 请顺便补一条单测验证限流返回", { exact: true }).waitFor()
    assert.equal(await page.locator('[data-composer-ref]').count(), 0, "quote pill clears after send")

    // 6. Simulate Agent editing -> breathing dot + refresh banner -> refresh clears banner
    await page.getByText("演示控制 ▾").click()
    await page.getByRole("button", { name: "模拟 Agent 正在改" }).click()
    await page.locator('[data-tree-breathing-dot="src/limiter/window.rs"]').waitFor()
    await page.locator('[data-file-updated-banner="src/limiter/window.rs"]').waitFor()
    await page.locator('[data-file-refresh="src/limiter/window.rs"]').click()
    assert.equal(await page.locator('[data-file-updated-banner="src/limiter/window.rs"]').count(), 0)

    // 7. Scenario B: verify all 8 file types and deleted file render cleanly
    await page.getByRole("button", { name: "场景 B：综合产出 (MOCK-2)" }).click()
    await page.locator('[data-files-workspace="deliverables"]').waitFor()
    await page.locator('[data-sheet-viewer]').waitFor()
    for (const [path, selector] of [
      ["outputs/demo-report.md", "[data-markdown-viewer]"],
      ["docs/legacy-draft.md", "[data-markdown-viewer]"],
      ["assets/demo-chart.png", "[data-image-viewer] img"],
      ["outputs/demo-prototype.html", "[data-html-sandbox-frame]"],
      ["docs/demo-research.pdf", "[data-pdf-viewer]"],
      ["docs/demo-spec.docx", "[data-word-viewer]"],
      ["outputs/demo-review.pptx", "[data-ppt-viewer]"],
    ]) {
      await page.locator(`[data-tree-file="${path}"]`).click()
      await page.locator(selector).waitFor()
    }
    await page.locator('[data-seg="all"]').click()
    await page.locator('[data-tree-file="scripts/calc.py"]').click()
    await page.locator('[data-code-source-viewer]').waitFor()

    await assertCleanPage(ctx, "desktop-interactive")
  } finally {
    await page.close()
  }

  // 8. Mobile 390px overview + drawer & interaction check
  const mOverviewCtx = await openMockedPage(browser, base, "/test/fixtures/item-files-prototype.html?mode=overview&scenario=git&clean=1", {
    width: 390,
    height: 844,
    dark: false,
  })
  try {
    await mOverviewCtx.page.locator('[data-title]').waitFor()
    await mOverviewCtx.page.locator('[data-seg="files"]').waitFor()
    await assertCleanPage(mOverviewCtx, "mobile-overview")
  } finally {
    await mOverviewCtx.page.close()
  }

  const mCtx = await openMockedPage(browser, base, "/test/fixtures/item-files-prototype.html?mode=files&scenario=git&clean=1", {
    width: 390,
    height: 844,
    dark: false,
  })
  try {
    await mCtx.page.locator('[data-mobile-files-bar]').waitFor()
    await mCtx.page.locator('[data-mobile-drawer-trigger]').click()
    await mCtx.page.locator('[data-mobile-files-drawer]').waitFor()
    await mCtx.page.locator('[data-mobile-files-drawer] [data-tree-file="src/limiter/store.rs"]').click()
    await mCtx.page.locator('[data-file-viewer="src/limiter/store.rs"]').waitFor()
    await assertCleanPage(mCtx, "mobile-interactive")
  } finally {
    await mCtx.page.close()
  }
}

async function stitchBeforeAfter(browser, beforePath, afterPath, outPath, dark) {
  const beforeB64 = (await readFile(beforePath)).toString("base64")
  const afterB64 = (await readFile(afterPath)).toString("base64")
  const page = await browser.newPage({ viewport: { width: 1680, height: 640 }, deviceScaleFactor: 2 })
  try {
    await page.setContent(`
      <!doctype html>
      <html>
        <body style="margin:0;padding:24px;background:${dark ? "#0b0c0e" : "#f3f4f6"};font-family:-apple-system,BlinkMacSystemFont,sans-serif;color:${dark ? "#edeef0" : "#1c2024"}">
          <div style="display:flex;align-items:baseline;justify-content:space-between;margin-bottom:16px">
            <div style="font-size:18px;font-weight:600">事项概览页改前 / 改后对照（${dark ? "暗色模式" : "亮色模式"}）</div>
            <div style="font-size:13px;opacity:.72">唯一新增：右上角标题操作区「概览 | 文件」分段开关，其余与现有 ItemView 完全一致</div>
          </div>
          <div style="display:grid;grid-template-columns:1fr 1fr;gap:20px">
            <div style="background:${dark ? "#16171a" : "#ffffff"};border:1px solid ${dark ? "#26282d" : "#e5e7eb"};border-radius:14px;overflow:hidden;box-shadow:0 4px 16px rgba(0,0,0,.08)">
              <div style="padding:10px 14px;font-size:13px;font-weight:600;border-bottom:1px solid ${dark ? "#26282d" : "#e5e7eb"}">改前 · 原版真实 ItemView</div>
              <img src="data:image/png;base64,${beforeB64}" style="display:block;width:100%;height:auto" />
            </div>
            <div style="background:${dark ? "#16171a" : "#ffffff"};border:1px solid ${dark ? "#26282d" : "#e5e7eb"};border-radius:14px;overflow:hidden;box-shadow:0 4px 16px rgba(0,0,0,.08)">
              <div style="padding:10px 14px;font-size:13px;font-weight:600;border-bottom:1px solid ${dark ? "#26282d" : "#e5e7eb"}">改后 · 夹具概览（标题区新增「概览 | 文件」）</div>
              <img src="data:image/png;base64,${afterB64}" style="display:block;width:100%;height:auto" />
            </div>
          </div>
        </body>
      </html>
    `)
    await page.locator("img").nth(1).evaluate((img) => img.complete || new Promise((r) => { img.onload = r }))
    await page.screenshot({ path: outPath, fullPage: true })
  } finally {
    await page.close()
  }
}

async function captureAllShots(browser, base) {
  await mkdir(OUT_DIR, { recursive: true })
  const entry = STATIC_BASE ? "/index.html" : "/test/fixtures/item-files-prototype.html"

  const shots = [
    { name: "01-overview", url: `${entry}?mode=overview&scenario=git&clean=1`, wait: '[data-item-usage]', w: 1280, h: 800 },
    { name: "02-files-mode", url: `${entry}?mode=files&scenario=git&quoted=1&clean=1`, wait: '[data-composer-ref]', w: 1280, h: 800 },
    { name: "03-two-sessions-split", url: `${entry}?mode=files&scenario=git&layout=split-sessions&clean=1`, wait: '[data-decision-wrap]', w: 1280, h: 800 },
    { name: "04-agent-editing", url: `${entry}?mode=files&scenario=git&editing=1&clean=1`, wait: '[data-file-updated-banner]', w: 1280, h: 800 },
    { name: "05-preview-sheet", url: `${entry}?mode=files&scenario=deliverables&preview=sheet&clean=1`, wait: '[data-sheet-viewer]', w: 1280, h: 800 },
    { name: "06-preview-html", url: `${entry}?mode=files&scenario=deliverables&preview=html&clean=1`, wait: '[data-html-sandbox-frame]', w: 1280, h: 800 },
    { name: "07-preview-pdf", url: `${entry}?mode=files&scenario=deliverables&preview=pdf&clean=1`, wait: '[data-pdf-viewer]', w: 1280, h: 800 },
    { name: "08-preview-ppt", url: `${entry}?mode=files&scenario=deliverables&preview=ppt&clean=1`, wait: '[data-ppt-viewer]', w: 1280, h: 800 },
    { name: "09-mobile-files", url: `${entry}?mode=files&scenario=git&clean=1`, wait: '[data-mobile-files-bar]', w: 390, h: 844 },
    { name: "10-mobile-drawer", url: `${entry}?mode=files&scenario=git&drawer=1&clean=1`, wait: '[data-mobile-files-drawer]', w: 390, h: 844 },
  ]

  for (const dark of [false, true]) {
    const suffix = dark ? "dark" : "light"
    const darkFlag = dark ? "&dark=1" : "&dark=0"

    // Capture baseline ItemView first for before/after comparison
    const baseCtx = await openMockedPage(browser, base, `${entry}?mode=baseline&scenario=git&clean=1${darkFlag}`, {
      width: 1280,
      height: 800,
      dark,
    })
    const baselinePath = resolve(OUT_DIR, `_baseline-overview-${suffix}.png`)
    try {
      await baseCtx.page.locator('[data-item-usage]').waitFor()
      await baseCtx.page.locator('[data-worklog]').waitFor()
      await waitSettle(baseCtx.page, 450)
      await assertCleanPage(baseCtx, `baseline-${suffix}`)
      await baseCtx.page.screenshot({ path: baselinePath })
    } finally {
      await baseCtx.page.close()
    }

    for (const s of shots) {
      const ctx = await openMockedPage(browser, base, `${s.url}${darkFlag}`, {
        width: s.w,
        height: s.h,
        dark,
      })
      try {
        await ctx.page.locator(s.wait).waitFor()
        await waitSettle(ctx.page, 450)
        if (s.name === "06-preview-html") {
          const frame = ctx.page.frameLocator("[data-html-sandbox-frame]")
          await frame.locator("#total-v").waitFor()
        }
        await assertCleanPage(ctx, `${s.name}-${suffix}`)
        await ctx.page.screenshot({ path: resolve(OUT_DIR, `${s.name}-${suffix}.png`) })
      } finally {
        await ctx.page.close()
      }
    }

    await stitchBeforeAfter(
      browser,
      baselinePath,
      resolve(OUT_DIR, `01-overview-${suffix}.png`),
      resolve(OUT_DIR, `11-overview-before-after-${suffix}.png`),
      dark,
    )
  }

  // Write manifest JSON for gallery packaging
  await writeFile(resolve(OUT_DIR, "manifest.json"), JSON.stringify({ generatedAt: new Date().toISOString(), count: 22 }, null, 2))
}

let supervisor = null
let base = STATIC_BASE
if (!base) {
  supervisor = createWebServerSupervisor({
    webRoot: resolve(import.meta.dirname, "../../.."),
  })
  const started = await supervisor.start()
  base = started.base
}

const browser = await chromium.launch({
  headless: true,
  ...(process.env.PLAYWRIGHT_EXECUTABLE ? { executablePath: process.env.PLAYWRIGHT_EXECUTABLE } : {}),
})

try {
  if (!STATIC_BASE) {
    await runInteractiveChecks(browser, base)
    await captureAllShots(browser, base)
  } else {
    // Offline static bundle verification: load overview & files mode and verify interactions work without dev server
    const ctx = await openMockedPage(browser, base, "/index.html?mode=overview&scenario=git", { width: 1280, height: 800 })
    try {
      await ctx.page.locator('[data-title]').waitFor()
      await ctx.page.locator('[data-seg="files"]').click()
      await ctx.page.locator('[data-files-workspace="git"]').waitFor()
      await ctx.page.locator('[data-quote-to-session="ses_a2"]').click()
      await ctx.page.locator('[data-composer-ref]').waitFor()
      await assertCleanPage(ctx, "static-bundle-offline")
    } finally {
      await ctx.page.close()
    }
  }
  console.log(JSON.stringify({ passed: true, mode: STATIC_BASE ? "static-verify" : "full-verify-and-capture", outDir: OUT_DIR }))
} catch (err) {
  console.error("[verify-and-capture] failed:", err)
  throw err
} finally {
  await browser.close()
  if (supervisor) await supervisor.close()
}
