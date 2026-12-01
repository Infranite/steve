import assert from "node:assert/strict"
import { mkdirSync } from "node:fs"

const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright")
const browser = await chromium.launch({
  headless: true,
  ...(process.env.PLAYWRIGHT_EXECUTABLE ? { executablePath: process.env.PLAYWRIGHT_EXECUTABLE } : {}),
})
const base = process.env.STEVE_TEST_WEB || "http://127.0.0.1:5193"
const shots = process.env.STEVE_TEST_SHOTS
if (shots) mkdirSync(shots, { recursive: true })

try {
  for (const width of [1280, 390]) {
    for (const theme of ["light", "dark"]) {
      const page = await browser.newPage({
        locale: "zh-CN",
        viewport: { width, height: 900 },
        reducedMotion: "reduce",
        colorScheme: theme,
      })
      const errors = []
      const domErrors = []
      page.on("pageerror", (e) => errors.push(e.message))
      page.on("console", (msg) => {
        if (msg.type() === "error") {
          const text = msg.text()
          if (/cannot be a descendant|validateDOMNesting|nested|Hydration/i.test(text)) {
            domErrors.push(text)
          }
        }
      })

      await page.route("**/*", (route) => {
        const u = new URL(route.request().url())
        if (u.origin !== new URL(base).origin) return route.abort()
        if (u.pathname.startsWith("/api/")) return route.fulfill({ status: 503, json: { error: "fixture" } })
        return route.continue()
      })

      await page.goto(`${base}/test/fixtures/decision-ask-markdown.html${theme === "dark" ? "?dark" : ""}`)
      await page.locator('[data-decision-id="dec_md_list"] .md ol').waitFor()
      await page.locator('[data-decision-id="dec_md_code"] .md pre code').waitFor()
      await page.locator('[data-decision-id="dec_md_paras"] .md p').nth(2).waitFor()

      // Structural & DOM nesting checks on all three cards
      for (const id of ["dec_md_list", "dec_md_code", "dec_md_paras"]) {
        const card = page.locator(`[data-decision-id="${id}"]`)
        const qCheck = await card.evaluate((el) => {
          const q = el.querySelector(".ui-dcc__q")
          const listbox = el.querySelector('[role="listbox"]')
          const nestedInP = el.querySelectorAll("p p, p div, p ol, p ul, p pre").length
          return {
            tagName: q?.tagName ?? "",
            qId: q?.id ?? "",
            boxLabel: el.getAttribute("aria-labelledby") ?? "",
            listLabel: listbox?.getAttribute("aria-labelledby") ?? "",
            nestedInP,
          }
        })
        assert.equal(qCheck.tagName, "DIV", `${id}: .ui-dcc__q must be <div>`)
        assert.ok(qCheck.qId.length > 0, `${id}: .ui-dcc__q must have id`)
        assert.equal(qCheck.boxLabel, qCheck.qId, `${id}: card aria-labelledby points to question div`)
        assert.equal(qCheck.listLabel, qCheck.qId, `${id}: listbox aria-labelledby points to question div`)
        assert.equal(qCheck.nestedInP, 0, `${id}: no block/paragraph elements nested inside <p>`)
      }

      // Case 1: Numbered list
      const card1 = page.locator('[data-decision-id="dec_md_list"]')
      const listInfo = await card1.evaluate((el) => {
        const ol = el.querySelector(".ui-dcc__q ol")
        const items = [...el.querySelectorAll(".ui-dcc__q ol > li")]
        return {
          count: items.length,
          listStyleType: ol ? getComputedStyle(ol).listStyleType : "",
          texts: items.map((li) => li.textContent?.trim() ?? ""),
        }
      })
      assert.equal(listInfo.count, 3, "numbered list renders 3 <li> items")
      assert.equal(listInfo.listStyleType, "decimal", "numbered list uses decimal markers")
      assert.equal(listInfo.texts[0], "先修前端提问卡 Markdown 渲染")
      assert.equal(listInfo.texts[1], "再补齐 Playwright 回归测试")
      assert.equal(listInfo.texts[2], "最后提交 Draft PR 等 CI 变绿")

      // Case 2: Bold + inline code + fenced code block
      const card2 = page.locator('[data-decision-id="dec_md_code"]')
      const codeInfo = await card2.evaluate((el) => {
        const p = el.querySelector(".ui-dcc__q p")
        const strong = el.querySelector('.ui-dcc__q strong, .ui-dcc__q [data-streamdown="strong"]')
        const inlineCodes = [...el.querySelectorAll(".ui-dcc__q :not(pre) > code")]
        const fencedCode = el.querySelector(".ui-dcc__q pre code")
        const visibleText = el.querySelector(".ui-dcc__q")?.textContent ?? ""
        return {
          strongText: strong?.textContent ?? "",
          strongWeight: strong ? Number(getComputedStyle(strong).fontWeight) : 0,
          pWeight: p ? Number(getComputedStyle(p).fontWeight) : 0,
          inlineTexts: inlineCodes.map((c) => c.textContent ?? ""),
          hasInlineBg: inlineCodes.every((c) => getComputedStyle(c).backgroundColor !== "rgba(0, 0, 0, 0)"),
          fencedText: fencedCode?.textContent?.trim() ?? "",
          hasRawAsterisks: visibleText.includes("**"),
          hasRawBackticks: visibleText.includes("`"),
        }
      })
      assert.equal(codeInfo.strongText, "无需改动网关和主仓")
      assert.ok(codeInfo.strongWeight > codeInfo.pWeight, `bold weight (${codeInfo.strongWeight}) > body weight (${codeInfo.pWeight})`)
      assert.deepEqual(codeInfo.inlineTexts, ["steve-extensions", "plugins/mod.rs:658-663"])
      assert.equal(codeInfo.hasInlineBg, true, "inline code renders with surface fill")
      assert.match(codeInfo.fencedText, /export const ready = true/)
      assert.equal(codeInfo.hasRawAsterisks, false, "no raw ** syntax leaked")
      assert.equal(codeInfo.hasRawBackticks, false, "no raw backticks leaked")

      // Case 3: Multi-paragraph spacing & single line breaks
      const card3 = page.locator('[data-decision-id="dec_md_paras"]')
      const paraInfo = await card3.evaluate((el) => {
        const ps = [...el.querySelectorAll(".ui-dcc__q p")]
        const input = el.querySelector(".ui-dcc__input")
        return {
          count: ps.length,
          tops: ps.map((p) => p.getBoundingClientRect().top),
          bottoms: ps.map((p) => p.getBoundingClientRect().bottom),
          firstHasBr: !!ps[0]?.querySelector("br"),
          inputAriaLabel: input?.getAttribute("aria-label") ?? "",
        }
      })
      assert.equal(paraInfo.count, 3, "three paragraphs rendered separately")
      assert.equal(paraInfo.firstHasBr, true, "single newline inside first paragraph rendered as <br>")
      assert.ok(paraInfo.tops[1] > paraInfo.bottoms[0], `paragraph 2 (${paraInfo.tops[1]}) is separated below paragraph 1 (${paraInfo.bottoms[0]})`)
      assert.ok(paraInfo.tops[2] > paraInfo.bottoms[1], `paragraph 3 (${paraInfo.tops[2]}) is separated below paragraph 2 (${paraInfo.bottoms[1]})`)
      assert.ok(paraInfo.inputAriaLabel.length > 0 && !paraInfo.inputAriaLabel.includes("[object Object]"))

      // Check zero horizontal overflow across viewport and cards
      const overflow = await page.evaluate(() => ({
        docOverflow: document.documentElement.scrollWidth > window.innerWidth,
        cardOverflows: [...document.querySelectorAll(".ui-dcc__box")].filter((b) => b.scrollWidth > b.clientWidth + 1).length,
      }))
      assert.equal(overflow.docOverflow, false, `no document horizontal overflow at ${width}px (${theme})`)
      assert.equal(overflow.cardOverflows, 0, `no card horizontal overflow at ${width}px (${theme})`)

      if (shots) {
        await page.screenshot({ path: `${shots}/ask-md-${width}-${theme}.png`, fullPage: true })
      }

      // Keyboard navigation & 1–9 shortcut preservation
      const firstOpt3 = card3.locator('[role="option"][data-row="0"]')
      await firstOpt3.focus()
      await page.keyboard.press("ArrowDown")
      const focusedRow = await page.evaluate(() => document.activeElement?.getAttribute("data-row"))
      assert.equal(focusedRow, "1", "ArrowDown moves focus to second option")
      await page.keyboard.press("1")
      await page.waitForFunction(() => Array.isArray(window.__calls) && window.__calls.length === 1)
      const calls = await page.evaluate(() => window.__calls)
      assert.deepEqual(calls, [{ id: "dec_md_paras", choice: "answer", text: "采用方案 A" }])

      assert.deepEqual(domErrors, [], `unexpected DOM nesting errors at ${width}px (${theme})`)
      assert.deepEqual(errors, [], `unexpected page errors at ${width}px (${theme})`)
      await page.close()
    }
  }
  console.log(JSON.stringify({ passed: true, scenarios: ["numbered list", "bold + inline code + fenced code", "multi-paragraph + line breaks", "1-9 keyboard & focus", "light/dark", "1280/390"] }))
} finally {
  await browser.close()
}
