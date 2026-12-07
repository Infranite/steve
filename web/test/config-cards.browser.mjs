import assert from "node:assert/strict"
import { mkdir } from "node:fs/promises"
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright")
const browser = await chromium.launch({ headless: true, ...(process.env.PLAYWRIGHT_EXECUTABLE ? { executablePath: process.env.PLAYWRIGHT_EXECUTABLE } : {}) })
const base = process.env.STEVE_TEST_WEB || "http://127.0.0.1:5197"
const shots = process.env.STEVE_TEST_SHOTS
if (shots) await mkdir(shots, { recursive: true })
const errors = []
try {
  for (const width of [1440, 390]) for (const theme of ["light", "dark"]) {
    const page = await browser.newPage({ locale: "zh-CN", viewport: { width, height: width === 390 ? 844 : 1000 }, reducedMotion: "reduce", colorScheme: theme })
    page.on("pageerror", e => errors.push(e.message))
    const calls = []
    // the Hub: apply / undo / drop of a draft
    await page.route("**/api/config/**", route => { calls.push(new URL(route.request().url()).pathname); return route.fulfill({ json: { ok: true } }) })
    await page.goto(base + "/test/fixtures/config-cards.html")
    const cards = page.locator("[data-proposal]")
    await cards.nth(2).waitFor()
    assert.deepEqual(await cards.evaluateAll(els => els.map(e => e.getAttribute("data-proposal"))), ["draft", "draft", "applied"], "an applied card stays applied after a reload")
    assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), "cards never widen the page")
    await page.waitForTimeout(300)
    if (shots) await page.screenshot({ path: `${shots}/config-${width}-${theme}.png`, animations: "disabled" })
    if (width === 1440 && theme === "light") {
      await cards.nth(0).locator("[data-drop]").click()
      await page.locator('[data-proposal="dropped"]').waitFor()
      await cards.nth(1).locator("[data-apply]").click()
      await page.waitForFunction(() => document.querySelectorAll('[data-proposal="applied"]').length === 2)
      await cards.nth(1).locator("[data-undo]").click()
      await page.waitForFunction(() => document.querySelectorAll('[data-proposal="draft"]').length === 1)
      assert.deepEqual(calls, ["/api/config/chg_quiet/drop", "/api/config/chg_dev/apply", "/api/config/chg_dev/undo"])
    }
    await page.close()
  }

  for (const width of [1440, 390]) {
    const page = await browser.newPage({ locale: "zh-CN", viewport: { width, height: width === 390 ? 844 : 1000 }, reducedMotion: "reduce", colorScheme: "light" })
    page.on("pageerror", e => errors.push(e.message))
    const calls = []
    await page.route("**/api/config/**", route => { calls.push(new URL(route.request().url()).pathname); return route.fulfill({ json: { ok: true } }) })
    await page.goto(base + "/test/fixtures/config-cards.html?main=1&owner=0")
    const cards = page.locator("[data-proposal]")
    await cards.nth(3).waitFor()
    assert.deepEqual(await cards.evaluateAll(els => els.map(e => e.getAttribute("data-proposal"))), ["draft", "applied", "draft", "draft"])
    assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), `non-admin main-bot config cards never widen ${width}px`)

    // 0: steve model draft -> Apply disabled + owner-only notice + Drop enabled
    assert.equal(await cards.nth(0).locator("[data-apply]").isDisabled(), true)
    assert.equal(await cards.nth(0).locator("[data-drop]").isDisabled(), false)
    assert.match(await cards.nth(0).locator("[data-proposal-owner-only]").innerText(), /仅实例管理员/)

    // 1: steve model applied (collapsed then expanded) -> Undo disabled + owner-only notice
    assert.equal(await cards.nth(1).locator("[data-undo]").isDisabled(), true)
    assert.match(await cards.nth(1).locator("[data-proposal-owner-only]").innerText(), /仅实例管理员/)
    await cards.nth(1).locator("[data-proposal-open]").click()
    await cards.nth(1).locator("[data-proposal-close]").waitFor()
    assert.equal(await cards.nth(1).locator("[data-undo]").isDisabled(), true)
    assert.match(await cards.nth(1).locator("[data-proposal-owner-only]").innerText(), /仅实例管理员/)

    // 2: steve non-model draft & 3: dev model draft -> Apply enabled + no owner-only notice
    assert.equal(await cards.nth(2).locator("[data-apply]").isDisabled(), false)
    assert.equal(await cards.nth(2).locator("[data-proposal-owner-only]").count(), 0)
    assert.equal(await cards.nth(3).locator("[data-apply]").isDisabled(), false)
    assert.equal(await cards.nth(3).locator("[data-proposal-owner-only]").count(), 0)

    await page.waitForTimeout(300)
    if (shots && width === 1440) await page.screenshot({ path: `${shots}/config-cards-non-admin.png`, animations: "disabled" })

    if (width === 1440) {
      await cards.nth(0).locator("[data-drop]").click()
      await page.locator('[data-proposal="dropped"]').waitFor()
      assert.equal(await cards.nth(0).getAttribute("data-proposal"), "dropped")
      assert.deepEqual(calls, ["/api/config/chg_steve_model_draft/drop"])
    }
    await page.close()
  }

  {
    const page = await browser.newPage({ locale: "zh-CN", viewport: { width: 1440, height: 1000 }, reducedMotion: "reduce", colorScheme: "light" })
    page.on("pageerror", e => errors.push(e.message))
    await page.goto(base + "/test/fixtures/config-cards.html?main=1&owner=1")
    const cards = page.locator("[data-proposal]")
    await cards.nth(3).waitFor()
    assert.equal(await page.locator("[data-proposal-owner-only]").count(), 0)
    assert.equal(await cards.nth(0).locator("[data-apply]").isDisabled(), false)
    assert.equal(await cards.nth(1).locator("[data-undo]").isDisabled(), false)
    await page.close()
  }

  /* A1 + A4: Non-ws-owner member sees models drafts disabled and cannot drop other/sentinel drafts, while own draft can be dropped. */
  {
    const page = await browser.newPage({ locale: "zh-CN", viewport: { width: 1440, height: 1000 }, reducedMotion: "reduce", colorScheme: "light" })
    page.on("pageerror", e => errors.push(e.message))
    const calls = []
    await page.route("**/api/config/**", route => { calls.push(new URL(route.request().url()).pathname); return route.fulfill({ json: { ok: true } }) })
    await page.goto(base + "/test/fixtures/config-cards.html?a14=1&wsRole=member&me=usr_carol&owner=1")
    const cards = page.locator("[data-proposal]")
    await cards.nth(3).waitFor()
    // 0: models draft by usr_bob -> apply disabled & drop disabled for usr_carol
    assert.equal(await cards.nth(0).locator("[data-apply]").isDisabled(), true)
    assert.equal(await cards.nth(0).locator("[data-drop]").isDisabled(), true)
    assert.match(await cards.nth(0).locator("[data-proposal-owner-only]").innerText(), /工作空间主人/)
    assert.match(await cards.nth(0).locator("[data-proposal-drop-owner-only]").innerText(), /工作空间主人/)
    // 1: models applied -> undo disabled (collapsed and expanded)
    assert.equal(await cards.nth(1).locator("[data-undo]").isDisabled(), true)
    assert.match(await cards.nth(1).locator("[data-proposal-owner-only]").innerText(), /工作空间主人/)
    await cards.nth(1).locator("[data-proposal-open]").click()
    assert.equal(await cards.nth(1).locator("[data-undo]").isDisabled(), true)
    assert.match(await cards.nth(1).locator("[data-proposal-owner-only]").innerText(), /工作空间主人/)
    // 2: usr_carol's own draft -> drop enabled, apply enabled
    assert.equal(await cards.nth(2).locator("[data-drop]").isDisabled(), false)
    assert.equal(await cards.nth(2).locator("[data-apply]").isDisabled(), false)
    assert.equal(await cards.nth(2).locator("[data-proposal-drop-owner-only]").count(), 0)
    // 3: sentinel creator "me" -> drop disabled for non-owner
    assert.equal(await cards.nth(3).locator("[data-drop]").isDisabled(), true)
    assert.match(await cards.nth(3).locator("[data-proposal-drop-owner-only]").innerText(), /工作空间主人/)
    if (shots) await page.screenshot({ path: `${shots}/config-cards-a14-member-1440-light.png`, animations: "disabled" })
    await cards.nth(2).locator("[data-drop]").click()
    await page.locator('[data-proposal="dropped"]').waitFor()
    assert.deepEqual(calls, ["/api/config/chg_own_draft/drop"])
    await page.close()
  }

  /* A1 + A4: Workspace owner can apply/undo models drafts and drop sentinel/other drafts. */
  {
    const page = await browser.newPage({ locale: "zh-CN", viewport: { width: 1440, height: 1000 }, reducedMotion: "reduce", colorScheme: "light" })
    page.on("pageerror", e => errors.push(e.message))
    await page.goto(base + "/test/fixtures/config-cards.html?a14=1&wsRole=owner&me=usr_owner&owner=0")
    const cards = page.locator("[data-proposal]")
    await cards.nth(3).waitFor()
    assert.equal(await page.locator("[data-proposal-owner-only]").count(), 0)
    assert.equal(await page.locator("[data-proposal-drop-owner-only]").count(), 0)
    assert.equal(await cards.nth(0).locator("[data-apply]").isDisabled(), false)
    assert.equal(await cards.nth(0).locator("[data-drop]").isDisabled(), false)
    assert.equal(await cards.nth(1).locator("[data-undo]").isDisabled(), false)
    assert.equal(await cards.nth(3).locator("[data-drop]").isDisabled(), false)
    await page.close()
  }

  /* A5 + B2: Shared owner settings (`quiet`, `noExecutor`) require workspace owner on apply/undo; per-member settings (`awayH`) require the drafter themselves on apply/undo (even workspace owners cannot apply/undo another user's `awayH` card); non-owner workspace settings (`depsAfter`) stay unlocked. */
  {
    const page = await browser.newPage({ locale: "zh-CN", viewport: { width: 1440, height: 1000 }, reducedMotion: "reduce", colorScheme: "light" })
    page.on("pageerror", e => errors.push(e.message))
    await page.goto(base + "/test/fixtures/config-cards.html?a5=1&wsRole=member&me=usr_carol&owner=1")
    const cards = page.locator("[data-proposal]")
    await cards.nth(4).waitFor()
    // 0: awayH draft by usr_carol -> per-member setting stays unlocked for usr_carol
    assert.equal(await cards.nth(0).locator("[data-apply]").isDisabled(), false)
    assert.equal(await cards.nth(0).locator("[data-drop]").isDisabled(), false)
    assert.equal(await cards.nth(0).locator("[data-proposal-owner-only]").count(), 0)
    // 1: awayH applied by usr_bob -> locked for usr_carol (both compact line and expanded card)
    assert.equal(await cards.nth(1).locator("[data-undo]").isDisabled(), true)
    assert.match(await cards.nth(1).locator("[data-proposal-owner-only]").innerText(), /只对本人生效/)
    await cards.nth(1).locator("[data-proposal-open]").click()
    assert.equal(await cards.nth(1).locator("[data-undo]").isDisabled(), true)
    assert.match(await cards.nth(1).locator("[data-proposal-owner-only]").innerText(), /只对本人生效/)
    // 2: quiet applied -> undo disabled
    assert.equal(await cards.nth(2).locator("[data-undo]").isDisabled(), true)
    assert.match(await cards.nth(2).locator("[data-proposal-owner-only]").innerText(), /工作空间主人/)
    // 3: depsAfter draft (non-owner setting) -> apply enabled, no owner-only notice
    assert.equal(await cards.nth(3).locator("[data-apply]").isDisabled(), false)
    assert.equal(await cards.nth(3).locator("[data-proposal-owner-only]").count(), 0)
    // 4: noExecutor draft by usr_carol -> apply disabled + owner-only notice, drop still enabled for drafter
    assert.equal(await cards.nth(4).locator("[data-apply]").isDisabled(), true)
    assert.equal(await cards.nth(4).locator("[data-drop]").isDisabled(), false)
    assert.match(await cards.nth(4).locator("[data-proposal-owner-only]").innerText(), /工作空间主人/)
    await page.close()
  }

  {
    const page = await browser.newPage({ locale: "zh-CN", viewport: { width: 1440, height: 1000 }, reducedMotion: "reduce", colorScheme: "light" })
    page.on("pageerror", e => errors.push(e.message))
    await page.goto(base + "/test/fixtures/config-cards.html?a5=1&wsRole=member&me=usr_bob&owner=0")
    const cards = page.locator("[data-proposal]")
    await cards.nth(4).waitFor()
    // 0: awayH draft by usr_carol -> locked for usr_bob (and drop also locked for non-owner non-drafter)
    assert.equal(await cards.nth(0).locator("[data-apply]").isDisabled(), true)
    assert.match(await cards.nth(0).locator("[data-proposal-owner-only]").innerText(), /只对本人生效/)
    assert.equal(await cards.nth(0).locator("[data-drop]").isDisabled(), true)
    // 1: awayH applied by usr_bob -> unlocked for usr_bob (both compact line and expanded card)
    assert.equal(await cards.nth(1).locator("[data-undo]").isDisabled(), false)
    assert.equal(await cards.nth(1).locator("[data-proposal-owner-only]").count(), 0)
    await cards.nth(1).locator("[data-proposal-open]").click()
    assert.equal(await cards.nth(1).locator("[data-undo]").isDisabled(), false)
    assert.equal(await cards.nth(1).locator("[data-proposal-owner-only]").count(), 0)
    await page.close()
  }

  {
    const page = await browser.newPage({ locale: "zh-CN", viewport: { width: 1440, height: 1000 }, reducedMotion: "reduce", colorScheme: "light" })
    page.on("pageerror", e => errors.push(e.message))
    await page.goto(base + "/test/fixtures/config-cards.html?a5=1&wsRole=owner&me=usr_owner&owner=0")
    const cards = page.locator("[data-proposal]")
    await cards.nth(4).waitFor()
    // 0 & 1: awayH cards by usr_carol / usr_bob -> still self-only locked even for workspace owner (drop stays enabled on card 0)
    assert.equal(await cards.nth(0).locator("[data-apply]").isDisabled(), true)
    assert.match(await cards.nth(0).locator("[data-proposal-owner-only]").innerText(), /只对本人生效/)
    assert.equal(await cards.nth(0).locator("[data-drop]").isDisabled(), false)
    assert.equal(await cards.nth(1).locator("[data-undo]").isDisabled(), true)
    assert.match(await cards.nth(1).locator("[data-proposal-owner-only]").innerText(), /只对本人生效/)
    // 2, 3, 4: quiet / depsAfter / noExecutor -> unlocked for workspace owner
    assert.equal(await cards.nth(2).locator("[data-undo]").isDisabled(), false)
    assert.equal(await cards.nth(2).locator("[data-proposal-owner-only]").count(), 0)
    assert.equal(await cards.nth(3).locator("[data-apply]").isDisabled(), false)
    assert.equal(await cards.nth(3).locator("[data-proposal-owner-only]").count(), 0)
    assert.equal(await cards.nth(4).locator("[data-apply]").isDisabled(), false)
    assert.equal(await cards.nth(4).locator("[data-proposal-owner-only]").count(), 0)
    await page.close()
  }

  assert.deepEqual(errors, [])
  console.log(JSON.stringify({ passed: true, scenarios: ["1440/390px × light/dark", "several drafts in one reply", "applied state from meta", "drop / apply / undo call the Hub", "no horizontal overflow"] }))
} finally { await browser.close() }
