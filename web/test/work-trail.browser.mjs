// Vite-only fixture; external Playwright prerequisite, no API calls.
// The work trail, in an agent's run and in Steve's conversation: calls of one kind merge into one line with chips, a
// step's verb follows its state, thinking streams while it runs and folds after, the latest plan stays open, the end is checked.
import assert from "node:assert/strict"
import { settle } from "./settle.mjs"
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright")
const browser = await chromium.launch({ headless: true, ...(process.env.PLAYWRIGHT_EXECUTABLE ? { executablePath: process.env.PLAYWRIGHT_EXECUTABLE } : {}) })
const base = process.env.STEVE_TEST_WEB || "http://127.0.0.1:5189"
const errors = []
/* a line's words; a tool call shown as a Tool Call Card says them in its summary (its name and status sit beside it) */
const lines = (loc) => loc.locator(":scope > li").evaluateAll((xs) => xs.map((x) => ((x.matches("[data-tool-card]") ? x.querySelector(".ui-tclc__summary") : x.querySelector("button, div"))?.textContent ?? "").trim()))
try {
  for (const [width, dark] of [[1280, false], [1280, true], [390, false]]) {
    const page = await browser.newPage({ locale: "zh-CN", viewport: { width, height: 1100 } })
    page.on("pageerror", (e) => errors.push(e.message))
    await page.route("**/*", (route) => new URL(route.request().url()).origin !== base || new URL(route.request().url()).pathname.startsWith("/api/") ? route.abort("blockedbyclient") : route.continue())

    /* live: the run's trail ends on the call running now, with a spinner and the present tense */
    await page.goto(`${base}/test/fixtures/work-trail.html${dark ? "?dark" : ""}`)
    const run = page.locator('[data-fixture="run"] [data-work="live"] [data-trail]').first()
    await run.waitFor()
    const live = await lines(run)
    assert.match(live.at(-1), /^正在运行 · 第 2 条命令/, JSON.stringify(live))
    assert.equal(await run.locator(':scope > li:last-child > [data-trail-marker="run"]').count(), 1)
    assert.ok(live.some((l) => /^读取了 5 个文件/.test(l)), JSON.stringify(live))
    assert.equal(await run.locator('[data-plan-step="run"]').count(), 1)
    assert.equal(await run.locator("[data-trail-end]").count(), 0)
    /* unified subtask view: subagent with nested child steps + cancel button, and non-cancellable background task */
    const sub = run.locator('[data-subtask-id="sub-brand"]')
    await sub.waitFor()
    if (width === 1280) {
      const subStyle = await sub.evaluate((el) => {
        const line = el.querySelector(".ui-pac__line")
        const pac = el.closest(".ui-pac")
        return {
          height: el.getBoundingClientRect().height,
          lineColor: line ? getComputedStyle(line).color : "",
          neutralColor: pac ? getComputedStyle(pac).color : "",
        }
      })
      assert.notEqual(subStyle.lineColor, subStyle.neutralColor, `session subtask running line must keep status color at 1280px (${JSON.stringify(subStyle)})`)
      assert.ok(subStyle.height < 72, `session subtask row must keep compact single-row height at 1280px (got ${subStyle.height}px)`)
    }
    const cancelBtn = run.locator('[data-subtask-cancel="sub-brand"]')
    assert.equal(await cancelBtn.count(), 1)
    assert.equal(await cancelBtn.evaluate((btn) => {
      const row = btn.closest('[data-subtask-id]')
      const br = btn.getBoundingClientRect()
      const rr = row ? row.getBoundingClientRect() : br
      return btn.scrollWidth <= btn.clientWidth + 1 && br.right <= rr.right + 1
    }), true, `subtask cancel button must not clip at width ${width}`)
    assert.equal(await run.locator('[data-subtask-id="bg-report-check"]').count(), 1)
    assert.equal(await run.locator('[data-subtask-cancel="bg-report-check"]').count(), 0)
    assert.equal(await run.locator('[data-subtask-detail="sub-brand"] [data-subtask-children="2"]').count(), 1)
    /* a single call is a Tool Call Card: the tool's own name, Steve's words as its summary, and opened what went in */
    const skill = run.locator('[data-tool-card="Skill"]')
    assert.equal(await skill.locator(".ui-tclc__name").textContent(), "Skill")
    await skill.locator(".ui-tclc__head").click()
    await settle(page)
    assert.match(await skill.locator(".ui-tclc__body").innerText(), /sweden-brief|加载瑞典上线调研模板/)

    /* Chat uses affectUI Thinking State; the agent transcript above still uses the detailed trail. */
    const steps = page.locator("[data-fixture-steps] .ui-thinkc")
    await steps.locator('[data-step-route]').waitFor()
    const bash = steps.locator('[data-step-tool="Bash"]')
    await bash.waitFor()
    assert.equal(await steps.getAttribute('data-status'), 'done')
    assert.equal(await steps.locator('[data-step-tool="Read"]').count(), 3)
    assert.equal(await steps.locator('[data-step-tool="Grep"]').count(), 2)
    assert.equal(await steps.locator('[data-step-status="error"]').count(), 1)
    assert.equal(await steps.locator('[data-outcome="done"]').count(), 1)
    await bash.locator('.ui-tclc__head').click()
    await bash.locator('pre').first().waitFor()
    assert.match(await steps.innerText(), /git log/)
    assert.match(await page.locator('[data-research-live]').innerText(), /Steve · 正在搜索/)
    assert.match(await page.locator("[data-fixture-think] [data-thinking]").textContent(), /正在思考\d+ 秒/)

    /* finished: thinking folds to its time, the trail closes with a check */
    await page.goto(`${base}/test/fixtures/work-trail.html?done${dark ? "&dark" : ""}`)
    await page.locator('[data-fixture="run"] [data-work="done"] > button').click()
    const fin = page.locator('[data-fixture="run"] [data-work="done"] [data-trail]').first()
    await fin.waitFor()
    const f = await lines(fin)
    assert.match(f[0], /^思考了 6 秒/, JSON.stringify(f))
    assert.match(f.at(-1), /^完成/, JSON.stringify(f))
    assert.equal(await fin.locator('[data-plan-step="run"]').count(), 0)
    await fin.locator('[data-subtask-id="sub-brand"]').hover()
    const usageTip = page.locator('[data-subtask-usage-hover="sub-brand"]')
    await usageTip.waitFor()
    const tipText = await usageTip.innerText()
    assert.ok(tipText.includes("1.8K") && tipText.includes("420") && tipText.includes("$0.01"), `hover tooltip must show reported usage: ${tipText}`)
    await fin.locator('[data-subtask-id="bg-report-check"]').hover()
    assert.equal(await page.locator('[data-subtask-usage-hover="bg-report-check"]').count(), 0, "unreported usage must not show tooltip")
    await fin.locator('[data-step-kind="th"] button').click()
    await fin.locator("[data-thought-body]").waitFor()
    /* expanded Bash Tool Call Card preserves full .steve path and multiline heredoc syntax without folding or flattening */
    await fin.locator('[data-step-group="run"] [data-slot="collapsible-trigger"]').click()
    const bashCard = fin.locator('[data-step-group="run"] [data-tool-card="Bash"]').first()
    await bashCard.waitFor()
    await bashCard.locator(".ui-tclc__head").click()
    await settle(page)
    const bashCardBody = await bashCard.locator(".ui-tclc__body").innerText()
    assert.ok(bashCardBody.includes("/Users/user/.steve/data/node/state/runs/r42/output.log"), `Tool Call Card should preserve full run path: ${bashCardBody}`)
    assert.ok(bashCardBody.includes("cat <<'EOF'"), `Tool Call Card should preserve heredoc quote: ${bashCardBody}`)
    assert.ok(bashCardBody.includes("hello world"), `Tool Call Card should preserve heredoc body: ${bashCardBody}`)
    assert.ok(!bashCardBody.includes("~/.steve/data/…"), `Tool Call Card must not collapse paths: ${bashCardBody}`)
    assert.ok(!bashCardBody.includes("then;"), `Tool Call Card must not rewrite syntax: ${bashCardBody}`)

    /* the same turn on a timeline: subtasks nest their child tool calls and surface reported tokens/cost */
    await page.locator('[data-fixture="run"] [data-work="done"] [data-seg="timeline"] >> visible=true').click()
    const trace = page.locator('[data-fixture="run"] [data-turn-trace="done"]')
    await trace.waitFor()
    assert.equal(await trace.locator('[role="treeitem"]').count(), 21)
    assert.equal(await trace.locator('[role="treeitem"][data-kind="subagent"]').count(), 2)
    assert.equal(await trace.locator('[role="treeitem"][data-kind="llm"]').count(), 2)
    assert.deepEqual(await trace.locator(".ui-trwc__stat dt").allTextContents(), ["用时", "估算花费", "Token", "思考", "工具调用", "失败"])
    assert.equal((await trace.locator(".ui-trwc__bar-head .ui-trwc__pill").textContent()).trim(), "完成")
    assert.match(await trace.locator(".ui-trwc__task").textContent(), /让我们在瑞典上线/)

    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth > innerWidth), false)
    await page.close()
  }
  assert.deepEqual(errors, [])
  console.log(JSON.stringify({ passed: true, scenarios: ["tool call card", "turn timeline", "merged lines with chips", "tense follows state", "live spinner on the running call", "plan card", "thinking stream and fold", "end check", "1280/390px", "light/dark"] }))
} finally { await browser.close() }
