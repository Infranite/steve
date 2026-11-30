/* The IM page's list of chats (#706): pages of 50, the state filter and search reset paging, closing and restoring a
 * chat (a failed write says so and changes nothing), restoring opens it, closing the open chat lands on the list, a
 * write that finishes under another filter refreshes the current one, and one that finishes after a workspace switch
 * does nothing. Fixture-only API; no request reaches a Hub. */
import assert from "node:assert/strict"
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright")
const browser = await chromium.launch({ headless: true, ...(process.env.PLAYWRIGHT_EXECUTABLE ? { executablePath: process.env.PLAYWRIGHT_EXECUTABLE } : {}) })
const base = process.env.STEVE_TEST_WEB || "http://127.0.0.1:5193"
let assertions = 0
try {
  for (const width of [390, 1280]) {
    const page = await browser.newPage({ locale: "zh-CN", viewport: { width, height: 844 } }), errors = []
    page.on("pageerror", e => errors.push(e.message))
    const rows = Array.from({ length: 237 }, (_, i) => ({ space: `chan:sp${i}`, space_id: `sp${i}`, name: `项目群 ${i}`, provider: "飞书", dm: false, member_count: 5, last_text: `最近消息 ${i}`, count: 1, last: 237 - i, closed: false, sent: i % 3 === 0, pendingApproval: i % 3 === 1 }))
    let fail = false, releaseMutation, delayed = false
    await page.route("**/api/**", async route => {
      const u = new URL(route.request().url()), p = decodeURIComponent(u.pathname)
      if (!p.startsWith("/api/")) return route.continue()
      if (p === "/api/conversations") {
        const q = u.searchParams.get("q") || "", state = u.searchParams.get("state"), offset = Number(u.searchParams.get("offset") || 0)
        const filtered = rows.filter(r => (!q || r.name.includes(q)) && (state === "replied" ? r.sent || r.pendingApproval : state === "all" || (state === "closed" ? r.closed : !r.closed)))
        return route.fulfill({ json: { conversations: filtered.slice(offset, offset + 50), has_more: offset + 50 < filtered.length, next_offset: offset + 50, total: filtered.length } })
      }
      /* this workspace has no channel account: the list shows every chat */
      if (p === "/api/conversations/channels") return route.fulfill({ json: { channels: [] } })
      if (p.endsWith("/preferences")) {
        if (delayed) await new Promise(resolve => { releaseMutation = resolve })
        if (fail) return route.fulfill({ status: 500, json: { error: "保存失败，请重试" } })
        const id = p.split("/")[3], row = rows.find(r => r.space === id)
        assert.ok(row); row.closed = route.request().postDataJSON().closed
        return route.fulfill({ json: { ok: true } })
      }
      const conv = /^\/api\/conversations\/(chan:sp\d+)\/(messages|record|read)$/.exec(p)
      if (conv) {
        const row = rows.find(r => r.space === conv[1])
        if (conv[2] === "messages") return route.fulfill({ json: { conversation: { ...row, kind: "group", system: "feishu", has_external: false, mode: "bot", connection: null }, messages: [] } })
        if (conv[2] === "record") return route.fulfill({ json: { records: [], has_more: false, next: null } })
        return route.fulfill({ json: { ok: true } })
      }
      /* the page's frame (Steve's state, the side rail) reads what it reads; nothing here answers it */
      return route.fulfill({ status: 404, json: { error: "fixture" } })
    })
    const pick = async (label) => {
      await page.locator('[data-select="conv-state"]').click()
      await page.getByRole("option", { name: label, exact: true }).click()
    }
    const closeRow = async (space) => {
      await page.locator(`[data-conversation-row="${space}"]`).hover()
      await page.locator(`[data-conversation-menu="${space}"]`).click()
      await page.locator('[data-conversation-close="close"]').click()
    }
    const search = page.getByRole("textbox", { name: "搜索会话" })

    await page.goto(base + "/test/fixtures/conversations.html#/im")
    await page.getByRole("button", { name: "打开：项目群 0", exact: true }).waitFor()
    assert.equal(await page.locator("[data-conversation-row]").count(), 50)
    await page.getByRole("button", { name: "加载更多" }).click()
    await page.getByRole("button", { name: "打开：项目群 99", exact: true }).waitFor()
    assert.equal(await page.locator("[data-conversation-row]").count(), 100)
    // Changing the filter resets paging; sent and approval-only rows both qualify.
    const replied = page.waitForResponse(r => new URL(r.url()).pathname === "/api/conversations" && new URL(r.url()).searchParams.get("state") === "replied")
    await pick("最近回复过的")
    await replied
    await page.waitForFunction(() => document.querySelectorAll("[data-conversation-row]").length === 50)
    await page.getByRole("button", { name: "打开：项目群 73", exact: true }).waitFor()
    assert.equal(await page.locator('[data-conversation-row="chan:sp0"]').count(), 1)
    assert.equal(await page.locator('[data-conversation-row="chan:sp1"]').count(), 1)
    assert.equal(await page.locator('[data-conversation-row="chan:sp2"]').count(), 0)
    await page.getByRole("button", { name: "加载更多" }).click()
    await page.getByRole("button", { name: "打开：项目群 148", exact: true }).waitFor()
    assert.equal(await page.locator("[data-conversation-row]").count(), 100)
    assert.ok((await page.locator("[data-conversation-row]").evaluateAll(els => els.map(el => el.dataset.conversationRow))).every(id => Number(id.split("sp")[1]) % 3 !== 2))
    await search.fill("项目群 236")
    await page.getByText("没有匹配的会话", { exact: true }).waitFor()
    assert.equal(await page.locator("[data-conversation-row]").count(), 0)
    await pick("未关闭")
    await page.getByRole("button", { name: "打开：项目群 236", exact: true }).waitFor()
    assert.equal(await page.locator("[data-conversation-row]").count(), 1)
    assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth))
    // Closing: a failed write says so and changes nothing; a good one folds the chat out of the list.
    fail = true
    await closeRow("chan:sp236")
    await page.getByRole("alert").waitFor()
    assert.equal(rows[236].closed, false)
    fail = false
    await closeRow("chan:sp236")
    await page.getByText("没有匹配的会话", { exact: true }).waitFor()
    assert.equal(rows[236].closed, true)
    // Restoring opens it; closing the open chat lands on the list.
    await page.reload()
    await pick("已关闭")
    await page.getByRole("button", { name: "恢复并打开：项目群 236", exact: true }).click()
    await page.waitForURL("**#/c/chan:sp236")
    assert.equal(rows[236].closed, false)
    await page.locator("[data-im-conversation] [data-im-menu]").click()
    await page.locator("[data-im-close]").click()
    await page.waitForURL(/#\/im\/?$/)
    assert.equal(rows[236].closed, true)
    assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth))
    // A write started under the old search refreshes the current one.
    await pick("未关闭")
    await search.fill("项目群 0")
    await page.getByRole("button", { name: "打开：项目群 0", exact: true }).waitFor()
    delayed = true
    await closeRow("chan:sp0")
    await search.fill("项目群 235")
    await page.getByRole("button", { name: "打开：项目群 235", exact: true }).waitFor()
    releaseMutation(); delayed = false
    await page.waitForFunction(() => { const b = document.querySelector('[data-conversation-row="chan:sp235"] button'); return !!b && !b.disabled })
    assert.equal(await page.locator("[data-conversation-row]").count(), 1)
    assert.equal(await search.inputValue(), "项目群 235")
    // #4: search and state filter stay intact across opening a chat row and going back on narrow viewports.
    await pick("全部")
    await search.fill("项目群 12")
    await page.getByRole("button", { name: "打开：项目群 12", exact: true }).waitFor()
    await page.getByRole("button", { name: "打开：项目群 12", exact: true }).click()
    await page.waitForURL("**#/c/chan:sp12")
    if (width >= 1024) {
      assert.equal(await search.inputValue(), "项目群 12", "search stays intact after opening chat")
      assert.match(await page.locator('[data-select="conv-state"]').innerText(), /全部/)
    } else {
      await page.locator("[data-im-back]").click()
      await page.waitForFunction(() => location.hash !== "#/c/chan:sp12")
      assert.equal(await search.inputValue(), "项目群 12", "search stays intact on back")
      assert.match(await page.locator('[data-select="conv-state"]').innerText(), /全部/)
    }

    // #10: after paging past 50 rows and scrolling down, `patch` does not reset paging and `chan_message` offers a quiet refresh.
    await pick("未关闭")
    await search.fill("")
    await page.getByRole("button", { name: "打开：项目群 1", exact: true }).waitFor()
    await page.getByRole("button", { name: "加载更多" }).click()
    await page.getByRole("button", { name: "打开：项目群 99", exact: true }).waitFor()
    await page.getByRole("button", { name: "加载更多" }).click()
    await page.getByRole("button", { name: "打开：项目群 149", exact: true }).waitFor()
    const scrolledTop = await page.evaluate(() => {
      const scroller = document.querySelector("[data-conversation-list] .overflow-y-auto")
      const target = document.querySelector('[data-conversation-row="chan:sp140"]')
      target?.scrollIntoView({ block: "center" })
      return scroller?.scrollTop ?? 0
    })
    assert.ok(scrolledTop > 500, `expected scrolled list, got ${scrolledTop}`)
    await page.evaluate(() => window.dispatchEvent(new CustomEvent("fixture-hub-event", { detail: { type: "patch" } })))
    await page.waitForTimeout(1000)
    assert.equal(await page.locator("[data-conversation-row]").count(), 150, "patch must not collapse paged list")
    assert.equal(await page.evaluate(() => document.querySelector("[data-conversation-list] .overflow-y-auto")?.scrollTop ?? 0), scrolledTop)
    assert.equal(await page.locator("[data-conv-refresh]").count(), 0)
    await page.evaluate(() => window.dispatchEvent(new CustomEvent("fixture-hub-event", { detail: { type: "chan_message", space_id: "sp0" } })))
    await page.locator("[data-conv-refresh]").waitFor()
    assert.equal(await page.locator("[data-conversation-row]").count(), 150, "chan_message keeps paged rows until refreshed")
    assert.equal(await page.evaluate(() => document.querySelector("[data-conversation-list] .overflow-y-auto")?.scrollTop ?? 0), scrolledTop)
    await page.locator("[data-conv-refresh]").click()
    await page.waitForFunction(() => document.querySelectorAll("[data-conversation-row]").length === 50)

    // A restore that finishes after a workspace switch does not open the chat.
    await page.evaluate(() => { location.hash = "#/im" })
    await pick("已关闭")
    await search.fill("项目群 0")
    delayed = true
    await page.getByRole("button", { name: "恢复并打开：项目群 0", exact: true }).click()
    await page.evaluate(() => window.dispatchEvent(new Event("fixture-workspace")))
    releaseMutation(); delayed = false
    await page.locator("[data-conversation-list]").waitFor()
    await page.waitForTimeout(100)
    assert.ok(page.url().endsWith("#/im") || page.url().endsWith("#/im/"), page.url())
    assert.deepEqual(errors, [])
    assertions += 28
    await page.close()
  }
  console.log(JSON.stringify({ passed: true, assertions, viewports: [390, 1280], conversations: 237 }))
} finally { await browser.close() }
