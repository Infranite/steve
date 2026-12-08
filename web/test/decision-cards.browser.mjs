import assert from "node:assert/strict"

const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright")
const browser = await chromium.launch({
  headless: true,
  ...(process.env.PLAYWRIGHT_EXECUTABLE ? { executablePath: process.env.PLAYWRIGHT_EXECUTABLE } : {}),
})
const base = process.env.STEVE_TEST_WEB || "http://127.0.0.1:5195"

try {
  for (const [width, theme] of [
    [1280, "light"],
    [1280, "dark"],
    [390, "light"],
    [390, "dark"],
  ]) {
    const page = await browser.newPage({
      locale: "zh-CN",
      viewport: { width, height: 844 },
      colorScheme: theme,
      reducedMotion: "reduce",
    })
    page.setDefaultTimeout(10_000)
    const errors = []
    page.on("pageerror", (e) => errors.push(e.message))
    try {
      await page.goto(`${base}/test/fixtures/decision-cards.html?${theme}`)
      await page.locator('[data-decision-wrap="ST-260"]').waitFor()
      await page.locator('[data-decision-wrap="ST-264"]').waitFor()
      await page.locator('[data-decision-wrap="ST-260"] [data-card-body] ol li').first().waitFor()
      await page.locator('[data-decision-wrap="ST-261"] [data-card-body] ul li').first().waitFor()
      await page.locator('[data-decision-wrap="ST-263"] [data-card-body] ul li').first().waitFor()
      await page.locator('[data-decision-wrap="ST-264"] [data-card-body] ol li').first().waitFor()

      assert.equal(
        await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth),
        true,
        `horizontal overflow at ${width}px (${theme})`,
      )

      // All 4 standard cards + long-body card keep 1-line title on 390px and never clip
      for (const itemId of ["ST-260", "ST-261", "ST-262", "ST-263", "ST-264"]) {
        const metrics = await page.locator(`[data-decision-wrap="${itemId}"]`).evaluate((wrap) => {
          const title = wrap.querySelector('.ui-dcc__q, .ui-apc__title, [data-slot="card-title"]')
          if (!title) return null
          const cs = getComputedStyle(title)
          const rect = title.getBoundingClientRect()
          const lh = Number.parseFloat(cs.lineHeight) || 20
          return {
            text: title.textContent?.trim() ?? "",
            height: rect.height,
            lineHeight: lh,
            scrollWidth: title.scrollWidth,
            clientWidth: title.clientWidth,
          }
        })
        assert.ok(metrics && metrics.text.length > 0, `${itemId} missing title`)
        assert.ok(
          metrics.height <= metrics.lineHeight * 1.7,
          `${itemId} wrapped onto multiple lines at ${width}px: height=${metrics.height}, lineHeight=${metrics.lineHeight}`,
        )
        assert.ok(
          metrics.scrollWidth <= metrics.clientWidth + 1,
          `${itemId} title clipped/ellipsized at ${width}px: ${metrics.scrollWidth} > ${metrics.clientWidth}`,
        )
      }

      // SKILL.md proposal renders impact, markdown steps, plain-language term, source link, action options (no bare yes/no)
      const skill = page.locator('[data-decision-wrap="ST-260"]')
      assert.match(await skill.locator("[data-card-impact]").innerText(), /5 步/)
      assert.equal(await skill.locator("[data-card-body] ol li").count(), 5)
      assert.ok((await skill.locator('[data-card-body] strong, [data-card-body] [data-streamdown="strong"]').count()) >= 1)
      assert.match(await skill.locator('[data-card-terms] [data-card-term="SKILL.md"]').innerText(), /操作手册/)
      assert.equal(await skill.locator('[data-card-sources] a[href="#/items/ST-260"]').count(), 1)
      const skillChoices = await skill.locator("[data-confirm-choice]").allInnerTexts()
      assert.ok(skillChoices.some((s) => s.includes("存成技能")))
      assert.ok(skillChoices.some((s) => s.includes("不用")))
      for (const s of skillChoices) {
        assert.equal(/^(yes|no|ok|是|否)$/i.test(s.trim()), false, `bare option label leaked: ${s}`)
      }

      // Ask / Approve / Fail structured sections
      const ask = page.locator('[data-decision-wrap="ST-261"]')
      assert.match(await ask.locator("[data-card-impact]").innerText(), /4 核/)
      assert.equal(await ask.locator("[data-card-body] ul li").count(), 2)
      assert.equal(await ask.locator('[data-card-sources] a[href="#/items/ST-261"]').count(), 1)

      const approve = page.locator('[data-decision-wrap="ST-262"]')
      assert.match(await approve.locator("[data-card-impact]").innerText(), /main/)
      assert.match(await approve.locator('[data-card-terms] [data-card-term="worktree"]').innerText(), /工作副本/)
      assert.equal(await approve.locator('[data-card-sources] a[href="#/items/ST-262"]').count(), 1)
      assert.match(await approve.locator("[data-approve]").innerText(), /推送并跑 CI/)
      assert.match(await approve.locator("[data-reject]").innerText(), /先不推送/)
      assert.match(await approve.locator("[data-card-option-effects]").innerText(), /工作分支/)

      const fail = page.locator('[data-decision-wrap="ST-263"]')
      assert.match(await fail.locator("[data-card-impact]").innerText(), /隔离端口/)
      assert.equal(await fail.locator("[data-card-body] ul li").count(), 2)
      assert.equal(await fail.locator('[data-card-sources] a[href="#/items/ST-263"]').count(), 1)

      // Long-body folding: collapsed by default -> "展开" -> "收起" -> back to "展开"
      const fold = page.locator('[data-decision-wrap="ST-264"]')
      assert.equal(await fold.locator("[data-card-body]").getAttribute("data-card-folded"), "true")
      const toggle = fold.locator("[data-card-body-toggle]")
      assert.equal((await toggle.innerText()).trim(), "展开")
      assert.equal(await toggle.getAttribute("aria-expanded"), "false")
      await toggle.click()
      assert.equal(await fold.locator("[data-card-body]").getAttribute("data-card-folded"), "false")
      assert.equal((await toggle.innerText()).trim(), "收起")
      assert.equal(await toggle.getAttribute("aria-expanded"), "true")
      assert.match(await fold.locator("[data-card-body]").innerText(), /第 12 项回归/)
      await toggle.click()
      assert.equal(await fold.locator("[data-card-body]").getAttribute("data-card-folded"), "true")
      assert.equal((await toggle.innerText()).trim(), "展开")

      // Clicking action button triggers decision callback once with choice id
      await skill.locator('[data-confirm-choice="yes"]').click()
      const calls = await page.evaluate(() => window.__calls)
      assert.deepEqual(calls, [{ id: "dec_skill", choice: "yes", text: undefined }])

      assert.deepEqual(errors, [], `unexpected page errors: ${errors.join("; ")}`)
    } finally {
      await page.close()
    }
  }
} finally {
  await browser.close()
}
