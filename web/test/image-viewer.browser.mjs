// Real-DOM Playwright regression suite for ImageViewer:
// 1. Zoomed single-click stays open, drag pans cleanly, double-click returns to fit, backdrop click closes.
// 2. Outputs gallery (sibling artifacts + folder images) keeps viewer open across slide switches and syncs on close.
// 3. <=520px mobile viewport keeps margin:0 with zero bottom clipping of the viewer / thumbnail strip.
// 4. Relative scale tolerance on ultra-tall (1170x50000) images enables zoom-out after one zoom-in and returns to fit on dblclick.
// 5. Overflowing thumbnail strip reaches thumbnail 0 cleanly at scrollLeft=0 without left clipping.
// 6. Custom download rejection surfaces error feedback with zero unhandled rejection, and in-flight download aborts on slide switch/close.
// 7. Markdown gallery keeps not-yet-loaded images (excluding failed), and Markdown/Delivery/Office image triggers are keyboard-accessible native buttons.
import assert from "node:assert/strict"
import { crc32, deflateRawSync } from "node:zlib"

const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright")
const browser = await chromium.launch({
  headless: true,
  ...(process.env.PLAYWRIGHT_CHANNEL ? { channel: process.env.PLAYWRIGHT_CHANNEL } : {}),
  ...(process.env.PLAYWRIGHT_EXECUTABLE ? { executablePath: process.env.PLAYWRIGHT_EXECUTABLE } : {}),
})
const base = process.env.STEVE_TEST_WEB || "http://127.0.0.1:5197"
const errors = []

function zip(files) {
  const parts = [], central = []
  let off = 0
  for (const [name, content] of Object.entries(files)) {
    const data = Buffer.isBuffer(content) ? content : Buffer.from(content)
    const comp = deflateRawSync(data)
    const nb = Buffer.from(name)
    const crc = crc32(data)
    const lh = Buffer.alloc(30)
    lh.writeUInt32LE(0x04034b50, 0); lh.writeUInt16LE(20, 4); lh.writeUInt16LE(0x0800, 6); lh.writeUInt16LE(8, 8)
    lh.writeUInt32LE(crc, 14); lh.writeUInt32LE(comp.length, 18); lh.writeUInt32LE(data.length, 22); lh.writeUInt16LE(nb.length, 26)
    const ch = Buffer.alloc(46)
    ch.writeUInt32LE(0x02014b50, 0); ch.writeUInt16LE(20, 4); ch.writeUInt16LE(20, 6); ch.writeUInt16LE(0x0800, 8); ch.writeUInt16LE(8, 10)
    ch.writeUInt32LE(crc, 16); ch.writeUInt32LE(comp.length, 20); ch.writeUInt32LE(data.length, 24); ch.writeUInt16LE(nb.length, 28); ch.writeUInt32LE(off, 42)
    parts.push(lh, nb, comp); central.push(ch, nb); off += 30 + nb.length + comp.length
  }
  const cd = Buffer.concat(central), end = Buffer.alloc(22)
  end.writeUInt32LE(0x06054b50, 0); end.writeUInt16LE(central.length / 2, 8); end.writeUInt16LE(central.length / 2, 10)
  end.writeUInt32LE(cd.length, 12); end.writeUInt32LE(off, 16)
  return Buffer.concat([...parts, cd, end])
}

const PNG_1X1 = Buffer.from("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jRZkAAAAASUVORK5CYII=", "base64")
const W = 'xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"'
const A = 'xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main"'
const rels = (xs) => `<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">${xs.map(([id, target]) => `<Relationship Id="${id}" Type="x" Target="${target}"/>`).join("")}</Relationships>`

const DOCX_FIXTURE = zip({
  "word/document.xml": `<w:document ${W}><w:body><w:p><w:r><w:drawing><a:blip xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" r:embed="rId5"/></w:drawing></w:r></w:p></w:body></w:document>`,
  "word/styles.xml": `<w:styles ${W}/>`,
  "word/_rels/document.xml.rels": rels([["rId5", "media/image1.png"]]),
  "word/media/image1.png": PNG_1X1,
})
const PPTX_FIXTURE = zip({
  "ppt/presentation.xml": `<p:presentation ${A}><p:sldIdLst><p:sldId id="256" r:id="rId2"/></p:sldIdLst></p:presentation>`,
  "ppt/_rels/presentation.xml.rels": rels([["rId2", "slides/slide1.xml"]]),
  "ppt/slides/slide1.xml": `<p:sld ${A}><p:cSld><p:spTree><p:pic><p:blipFill><a:blip r:embed="rId2"/></p:blipFill><p:spPr><a:xfrm><a:off x="0" y="3000"/></a:xfrm></p:spPr></p:pic></p:spTree></p:cSld></p:sld>`,
  "ppt/slides/_rels/slide1.xml.rels": rels([["rId2", "../media/image1.png"]]),
  "ppt/media/image1.png": PNG_1X1,
})

function attachErrorListeners(page) {
  page.on("pageerror", (e) => errors.push(`pageerror: ${e.message}`))
  page.on("console", (m) => {
    if (m.type() === "error" && /In HTML,|cannot contain a nested|Base UI:/.test(m.text())) {
      errors.push(`console: ${m.text()}`)
    }
  })
}

async function waitImageDecoded(page, selector, requireMeasured = false) {
  await page.waitForFunction(
    ([sel, measured]) => {
      const img = document.querySelector(sel)
      return Boolean(img && img.complete && img.naturalWidth > 0 && (!measured || img.style.transform))
    },
    [selector, requireMeasured],
  )
}

try {
  /* ── Part 1: Direct ImageViewer interactions, tall screenshot, mobile <=520px, strip overflow, download error/abort, Markdown & Delivery a11y ── */
  const page = await browser.newPage({ locale: "zh-CN", viewport: { width: 1280, height: 800 }, reducedMotion: "reduce" })
  attachErrorListeners(page)

  let releaseSlowImage
  const slowImagePending = new Promise((resolve) => {
    releaseSlowImage = resolve
  })

  await page.route((u) => u.pathname.startsWith("/api/"), async (route) => {
    const u = new URL(route.request().url())
    if (u.pathname === "/api/files/md_loaded" || u.pathname === "/api/files/md_badge" || u.pathname === "/api/file-deliveries/del_img/content") {
      return route.fulfill({ status: 200, contentType: "image/png", body: PNG_1X1 })
    }
    if (u.pathname === "/api/files/md_slow") {
      await slowImagePending
      return route.fulfill({ status: 200, contentType: "image/png", body: PNG_1X1 })
    }
    if (u.pathname === "/api/files/md_fail") {
      return route.fulfill({ status: 404, contentType: "application/json", body: '{"error":"not_found"}' })
    }
    if (u.pathname === "/api/file-deliveries/del_img") {
      return route.fulfill({
        status: 200,
        contentType: "application/json",
        body: JSON.stringify({
          id: "del_img",
          workspace_id: "default",
          name: "delivery-photo.png",
          title: "交付示例图",
          mime: "image/png",
          size: PNG_1X1.length,
          kind: "file",
          created: Date.now(),
          content_url: "/api/file-deliveries/del_img/content",
          download_url: "/api/file-deliveries/del_img/content?download=1",
          can_manage: false,
          preview: null,
        }),
      })
    }
    return route.fulfill({ status: 404, contentType: "application/json", body: '{"error":"unexpected"}' })
  })

  await page.goto(`${base}/test/fixtures/image-viewer.html`)

  /* 1. Blocker 1: Zoomed single-click stays open, drag pans, double-click returns to fit, backdrop click closes. */
  await page.locator("[data-open-large]").click()
  await page.locator("[data-image-viewer]").waitFor()
  await waitImageDecoded(page, "[data-image-viewer-img]", true)
  assert.equal(await page.locator("[data-image-viewer-fit]").getAttribute("aria-pressed"), "true", "opens in fit mode")

  // Zoom to 1:1 (1920x1080 > 1280x800 => pannable = true).
  await page.locator("[data-image-viewer-actual]").click()
  await page.waitForFunction(() => document.querySelector("[data-image-viewer-scale]")?.textContent === "100%")
  assert.equal(await page.locator("[data-image-viewer-actual]").getAttribute("aria-pressed"), "true")

  // Single-click the zoomed image: viewer MUST stay open!
  const imgBox = await page.locator("[data-image-viewer-img]").boundingBox()
  assert.ok(imgBox && imgBox.width > 1200, "image breaks well past legacy 448px cap")
  await page.mouse.click(imgBox.x + imgBox.width / 2, imgBox.y + imgBox.height / 2)
  await page.waitForTimeout(80)
  assert.equal(await page.locator("[data-image-viewer]").isVisible(), true, "single-click on zoomed image must NOT close viewer")

  // Drag the zoomed image: transform pan MUST change and viewer MUST stay open.
  const beforeTransform = await page.locator("[data-image-viewer-img]").evaluate((el) => el.style.transform)
  const cx = imgBox.x + imgBox.width / 2
  const cy = imgBox.y + imgBox.height / 2
  await page.mouse.move(cx, cy)
  await page.mouse.down()
  await page.mouse.move(cx + 80, cy + 40, { steps: 6 })
  await page.mouse.up()
  await page.waitForTimeout(50)
  const afterDragTransform = await page.locator("[data-image-viewer-img]").evaluate((el) => el.style.transform)
  assert.notEqual(afterDragTransform, beforeTransform, "dragging zoomed image pans it")
  assert.equal(await page.locator("[data-image-viewer]").isVisible(), true, "drag release must NOT close viewer")

  // Double-click the zoomed image: MUST return to fit (NOT close viewer!).
  await page.mouse.dblclick(cx, cy)
  await page.waitForFunction(() => document.querySelector("[data-image-viewer-fit]")?.getAttribute("aria-pressed") === "true")
  assert.equal(await page.locator("[data-image-viewer]").isVisible(), true, "double-click returns to fit and stays open")

  // Click empty backdrop on the left side of stage (outside the fitted image): MUST close viewer.
  const stageBox = await page.locator("[data-image-viewer-stage]").boundingBox()
  await page.mouse.click(stageBox.x + 8, stageBox.y + 8)
  await page.locator("[data-image-viewer]").waitFor({ state: "detached" })

  /* 2. Should-fix 1 + Blocker 3 + Should-fix 3 + Should-fix 2 + Follow-up 1 at <=520px mobile viewport (390x664). */
  await page.setViewportSize({ width: 390, height: 664 })

  // Ultra-tall 1170x50000 screenshot on 390x664 mobile: zoom-in once enables zoom-out; dblclick returns to fit.
  await page.locator("[data-open-tall]").click()
  await page.locator("[data-image-viewer]").waitFor()
  await waitImageDecoded(page, "[data-image-viewer-img]", true)
  await page.waitForFunction(() => document.querySelector("[data-image-viewer-scale]")?.textContent === "1%")
  assert.equal(await page.locator("[data-image-viewer-zoom-out]").isDisabled(), true, "tall image starts at min/fit scale")
  await page.locator("[data-image-viewer-zoom-in]").click()
  assert.equal(await page.locator("[data-image-viewer-zoom-out]").isDisabled(), false, "zoom-out unlocks after single zoom-in on ultra-tall image")
  assert.equal(await page.locator("[data-image-viewer-fit]").getAttribute("aria-pressed"), "false", "no longer considered at fit after zoom-in")
  await page.locator("[data-image-viewer-zoom-in]").click()
  await page.locator("[data-image-viewer-zoom-in]").click()
  await page.locator("[data-image-viewer-img]").dblclick()
  await page.waitForFunction(() => document.querySelector("[data-image-viewer-fit]")?.getAttribute("aria-pressed") === "true")
  await page.keyboard.press("Escape")
  await page.locator("[data-image-viewer]").waitFor({ state: "detached" })

  // Mobile <=520px layout (Blocker 3) + 16-image strip overflow (Should-fix 3) + download rejection/abort (Should-fix 2 + Follow-up 1).
  await page.locator("[data-open-strip]").click()
  await page.locator("[data-image-viewer]").waitFor()
  await waitImageDecoded(page, "[data-image-viewer-img]")

  const mobileLayout = await page.evaluate(() => {
    const panel = document.querySelector("[data-image-viewer]")
    const bar = document.querySelector("[data-image-viewer-bar]")
    const strip = document.querySelector("[data-image-viewer-strip]")
    const firstThumb = document.querySelector('[data-image-viewer-thumb="0"]')
    const cs = getComputedStyle(panel)
    const pr = panel.getBoundingClientRect()
    const br = bar.getBoundingClientRect()
    const sr = strip.getBoundingClientRect()
    strip.scrollLeft = 0
    const tr0 = firstThumb.getBoundingClientRect()
    return {
      innerHeight: window.innerHeight,
      innerWidth: window.innerWidth,
      marginTop: cs.marginTop,
      marginBottom: cs.marginBottom,
      marginLeft: cs.marginLeft,
      marginRight: cs.marginRight,
      panelTop: pr.top,
      panelBottom: pr.bottom,
      panelLeft: pr.left,
      panelRight: pr.right,
      barTop: br.top,
      stripBottom: sr.bottom,
      stripScrollWidth: strip.scrollWidth,
      stripClientWidth: strip.clientWidth,
      stripLeft: sr.left,
      thumb0Left: tr0.left,
    }
  })
  assert.equal(mobileLayout.marginTop, "0px")
  assert.equal(mobileLayout.marginBottom, "0px", "<=520px mobile viewer must override dialog-clean bottom-sheet margin")
  assert.equal(mobileLayout.marginLeft, "0px")
  assert.equal(mobileLayout.marginRight, "0px")
  assert.ok(
    Math.abs(mobileLayout.panelTop) <= 1 && Math.abs(mobileLayout.panelBottom - mobileLayout.innerHeight) <= 1,
    `panel fills viewport vertically: ${JSON.stringify(mobileLayout)}`,
  )
  assert.ok(
    Math.abs(mobileLayout.panelLeft) <= 1 && Math.abs(mobileLayout.panelRight - mobileLayout.innerWidth) <= 1,
    `panel fills viewport horizontally: ${JSON.stringify(mobileLayout)}`,
  )
  assert.ok(mobileLayout.barTop >= 0 && mobileLayout.stripBottom <= mobileLayout.innerHeight + 1, "top bar and bottom thumbnail strip are not clipped")
  assert.ok(mobileLayout.stripScrollWidth > mobileLayout.stripClientWidth, "16 thumbnails overflow 390px strip")
  assert.ok(mobileLayout.thumb0Left >= mobileLayout.stripLeft, "first thumbnail is completely reachable at scrollLeft=0 without left clipping")

  // Slide 0: download rejects -> visible error alert + toast, ZERO unhandled rejection.
  await page.locator("[data-image-viewer-download]").click()
  await page.locator("[data-image-viewer-download-error]").waitFor()
  assert.match(await page.locator("[data-image-viewer-download-error]").innerText(), /模拟下载失败/)

  // Slide 1: start hanging download, then switch to slide 2 -> AbortSignal MUST abort!
  await page.locator("[data-image-viewer-next]").click()
  await page.waitForFunction(() => document.querySelector("[data-image-viewer-count]")?.textContent === "2 / 16")
  await page.locator("[data-image-viewer-download]").click()
  await page.locator("[data-image-viewer-next]").click()
  await page.waitForFunction(() => document.querySelector("[data-image-viewer-count]")?.textContent === "3 / 16")
  assert.equal(await page.evaluate(() => window.__downloadAborted), 1, "switching slide aborts in-flight download")
  await page.keyboard.press("Escape")
  await page.locator("[data-image-viewer]").waitFor({ state: "detached" })

  /* 3. Should-fix 4 & 5: Markdown lazy/unloaded sibling inclusion + native <button> keyboard trigger + DeliveryView keyboard trigger. */
  await page.setViewportSize({ width: 1280, height: 800 })
  await waitImageDecoded(page, '[data-case="md-gallery"] img[alt="已加载图"]')
  await page.locator('[data-case="md-gallery"] [data-md-image-error]').waitFor()

  // Verify linked image did NOT render a nested <button> inside <a>.
  assert.equal(await page.locator('[data-case="md-linked"] a button').count(), 0, "linked markdown image has no nested button inside anchor")

  // Focus Markdown image native <button> and open with Enter while second image is still pending!
  const mdTrigger = page.locator('[data-case="md-gallery"] button').filter({ has: page.locator('img[alt="已加载图"]') })
  assert.equal(await mdTrigger.count(), 1, "markdown image is wrapped in a native <button>")
  assert.match((await mdTrigger.getAttribute("aria-label")) ?? "", /已加载图/)
  await mdTrigger.focus()
  await page.keyboard.press("Enter")
  await page.locator("[data-image-viewer]").waitFor()
  // Loaded image + still-loading slow image = 2 items (failed 404 image excluded!).
  assert.equal(await page.locator("[data-image-viewer-count]").innerText(), "1 / 2", "markdown gallery retains not-yet-loaded images and skips failed ones")
  releaseSlowImage()
  await page.keyboard.press("ArrowRight")
  await page.waitForFunction(() => document.querySelector("[data-image-viewer-count]")?.textContent === "2 / 2")
  await waitImageDecoded(page, "[data-image-viewer-img]")
  await page.keyboard.press("Escape")
  await page.locator("[data-image-viewer]").waitFor({ state: "detached" })

  // DeliveryView image trigger is a native <button> operable via keyboard Enter.
  await waitImageDecoded(page, '[data-case="delivery-image"] [data-delivery-image]')
  const deliveryBtn = page.locator('[data-case="delivery-image"] button').filter({ has: page.locator("[data-delivery-image]") })
  assert.equal(await deliveryBtn.count(), 1, "delivery image is wrapped in a native <button>")
  assert.match((await deliveryBtn.getAttribute("aria-label")) ?? "", /交付示例图/)
  await deliveryBtn.focus()
  await page.keyboard.press("Enter")
  await page.locator("[data-image-viewer]").waitFor()
  await page.keyboard.press("Escape")
  await page.locator("[data-image-viewer]").waitFor({ state: "detached" })
  await page.close()

  /* ── Part 2: Blocker 2 & Should-fix 5 on real Outputs gallery (sibling artifacts + folder + OfficeView docx/pptx) ── */
  const outPage = await browser.newPage({ locale: "zh-CN", viewport: { width: 1280, height: 900 }, reducedMotion: "reduce" })
  attachErrorListeners(outPage)
  const outFiles = {
    a_img1: PNG_1X1,
    a_img2: PNG_1X1,
    a_img3: PNG_1X1,
    "a_rec/d1.png": PNG_1X1,
    "a_rec/d2.png": PNG_1X1,
    a_docx: DOCX_FIXTURE,
    a_pptx: PPTX_FIXTURE,
  }
  await outPage.route((u) => u.pathname.startsWith("/api/"), (route) => {
    const u = new URL(route.request().url())
    const m = /^\/api\/items\/ST-9\/artifacts\/([^/]+)\/raw$/.exec(u.pathname)
    const key = m && (u.searchParams.get("path") ? `${m[1]}/${u.searchParams.get("path")}` : m[1])
    const body = key && outFiles[key]
    return body
      ? route.fulfill({ status: 200, body, contentType: key.endsWith(".png") || key.startsWith("a_img") ? "image/png" : "application/octet-stream" })
      : route.fulfill({ status: 503, json: { error: "fixture" } })
  })
  await outPage.goto(`${base}/test/fixtures/outputs.html`)
  await outPage.evaluate(() => localStorage.removeItem("fx-hub"))
  await outPage.reload()
  await outPage.locator("[data-title]").first().waitFor()
  await outPage.locator('[data-seg="outputs"]:visible, [data-workbench-launch="outputs"]:visible').first().click()
  await outPage.locator("[data-out-id=a_img1]").waitFor()

  // Sibling artifact gallery: open viewer, switch 1/3 -> 2/3 -> 3/3 without viewer closing, then close and verify gallery synced!
  await outPage.locator("[data-out-id=a_img1]").click()
  await outPage.locator("[data-preview] [data-gallery-lightbox]").click()
  await outPage.locator("[data-image-viewer]").waitFor()
  assert.equal(await outPage.locator("[data-image-viewer-count]").innerText(), "1 / 3")
  await outPage.locator("[data-image-viewer-next]").click()
  await outPage.waitForFunction(() => document.querySelector("[data-image-viewer-count]")?.textContent === "2 / 3")
  assert.equal(await outPage.locator("[data-image-viewer]").isVisible(), true, "outputs sibling gallery viewer stays open on Next")
  await outPage.keyboard.press("ArrowRight")
  await outPage.waitForFunction(() => document.querySelector("[data-image-viewer-count]")?.textContent === "3 / 3")
  await outPage.keyboard.press("Escape")
  await outPage.locator("[data-image-viewer]").waitFor({ state: "detached" })
  await outPage.waitForFunction(() => document.querySelector("[data-gallery-count]")?.textContent === "3 / 3")
  await outPage.keyboard.press("Escape")
  await outPage.locator("[data-preview]").waitFor({ state: "detached" })

  // Folder gallery (a_rec/d1.png -> d2.png): viewer stays open across folder image switch!
  await outPage.locator("[data-out-records-toggle]").click()
  await outPage.locator("[data-out-id=a_rec]").click()
  await outPage.locator("[data-preview] [data-out-browse]").click()
  await outPage.locator("[data-preview] [data-gallery-lightbox]").click()
  await outPage.locator("[data-image-viewer]").waitFor()
  assert.equal(await outPage.locator("[data-image-viewer-count]").innerText(), "1 / 2")
  await outPage.locator("[data-image-viewer-next]").click()
  await outPage.waitForFunction(() => document.querySelector("[data-image-viewer-count]")?.textContent === "2 / 2")
  assert.equal(await outPage.locator("[data-image-viewer]").isVisible(), true, "outputs folder gallery viewer stays open on Next")
  await outPage.keyboard.press("Escape")
  await outPage.locator("[data-image-viewer]").waitFor({ state: "detached" })
  await outPage.keyboard.press("Escape")
  await outPage.locator("[data-preview]").waitFor({ state: "detached" })

  // OfficeView docx + pptx: embedded images are native focusable <button> triggers operable via Enter!
  for (const [outId, scope] of [["a_docx", "[data-office=docx]"], ["a_pptx", "[data-office-slide='1']"]]) {
    await outPage.locator(`[data-out-id=${outId}]`).click()
    await outPage.locator(`[data-preview] ${scope}`).waitFor()
    const officeBtn = outPage.locator(`[data-preview] ${scope} button`).filter({ has: outPage.locator("img") }).first()
    assert.equal(await officeBtn.count(), 1, `${outId} image is wrapped in a native <button>`)
    assert.ok((await officeBtn.getAttribute("aria-label"))?.length > 0, `${outId} button has readable aria-label`)
    await officeBtn.focus()
    await outPage.keyboard.press("Enter")
    await outPage.locator("[data-image-viewer]").waitFor()
    await outPage.keyboard.press("Escape")
    await outPage.locator("[data-image-viewer]").waitFor({ state: "detached" })
    await outPage.keyboard.press("Escape")
    await outPage.locator("[data-preview]").waitFor({ state: "detached" })
  }
  await outPage.close()

  assert.deepEqual(errors, [], `unexpected browser/console errors: ${errors.join("; ")}`)
  console.log(
    JSON.stringify({
      passed: true,
      scenarios: [
        "zoomed single-click stays open, drag pans, double-click resets to fit, backdrop closes",
        "ultra-tall 1170x50000 relative scale tolerance",
        "<=520px mobile layout margin:0 with no bottom clipping",
        "overflowing 16-image strip reaches thumb 0 without left clipping",
        "download error handled + in-flight download aborted on slide switch",
        "markdown lazy gallery inclusion + native button keyboard a11y + linked image no nested button",
        "delivery image native button keyboard a11y",
        "outputs sibling & folder galleries keep viewer open across switches and sync on close",
        "office docx/pptx native button keyboard a11y",
      ],
    }),
  )
} finally {
  await browser.close()
}
