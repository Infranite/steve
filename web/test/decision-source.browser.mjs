import assert from "node:assert/strict"
import { mkdirSync } from "node:fs"
/* ST-29: a decision in an IM conversation is answered in that conversation, once, and stays closed after a reload;
 * a follow-up question in your own conversation is answered once. Mocked API, no Hub. */
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright")
const browser = await chromium.launch({ headless: true, ...(process.env.PLAYWRIGHT_EXECUTABLE ? { executablePath: process.env.PLAYWRIGHT_EXECUTABLE } : {}) })
const base = process.env.STEVE_TEST_WEB || "http://127.0.0.1:5193"
const shots = process.env.STEVE_TEST_SHOTS
if (shots) mkdirSync(shots, { recursive: true })
const badge = { space: "chan:sp1", space_id: "sp1", name: "示例 Agent 交流群", kind: "group", dm: false, system: "feishu", provider: "飞书", has_external: false, member_count: 0, mode: "bot" }
let out = "draft", decided = [], said = [], gate = null, late = false, delayCtxMs = 0
const outContextPayload = () => ({
  space: { id: "sp1", name: "示例 Agent 交流群", kind: "group", external: false, member_count: 6 },
  recipient: { space_id: "sp1", space_name: "示例 Agent 交流群", kind: "group", member_count: 6, has_external: false, reply_to_sender: "周明" },
  speaker: { as_you: false, mode: "bot", name: "Steve" },
  as_you: false, persona: "Steve", text: "这条消息看起来是发给林知远的，而且没写完，你是想让我帮忙处理吗？", ai_mark: false,
  why: "对方提到明天安排但未写明具体事项，需要确认是否转交或补充背景",
  disclosure: { verdict: "pass" },
  reply_to: { id: "cm_in", sender: "周明", text: "@林知远 明天", at: Date.now() - 60000 },
  before: [],
})
const messages = () => [
  { id: "m1", author: "me", text: "@林知远 明天", item_id: null, meta: { chan: { message: "cm_in", sender: "周明" } }, created: Date.now() - 60000, reaction: out === "draft" ? { state: "ack", emoji: null, as_user: false, error: null, updated: 1 } : { state: "cleared", emoji: null, as_user: false, error: null, updated: 2 }, channel_message: null },
  { id: "m2", author: "steve", text: "这条消息看起来是发给林知远的，而且没写完，你是想让我帮忙处理吗？", item_id: null, created: Date.now() - 50000,
    meta: { origin: "m1", ask: { options: ["这条是发给林知远的，我不用处理", "想让我帮你处理什么？请补充完整"] }, chan_out: { message: "cm_out", status: out, decision: out === "draft" ? "dc1" : null } } },
]
const records = (extra = 0) => [
  ...Array.from({ length: extra }, (_, i) => ({
    id: `cm_pre_${i}`, space_id: "sp1", direction: i % 2 ? "out" : "in",
    sender: { name: i % 2 ? "Steve" : "周明", party_id: null, avatar: {} },
    persona_id: null, on_behalf: "none", text: `前置讨论第 ${i + 1} 条：确认环境、发布窗口和依赖项状态。`,
    attachments: [], mentions: [], status: "sent", thread_key: null, reply_to: null, event_id: null,
    work_item_id: null, decision_id: null, created: Date.now() - (200 - i) * 60_000,
    sent: null, purged: null, basis: null, history: null, open_url: null, turn: null,
  })),
  { id: "cm_in", space_id: "sp1", direction: "in", sender: { name: "周明", party_id: null, avatar: {} }, persona_id: null, on_behalf: "none", text: "@林知远 明天", attachments: [], mentions: [], status: "received", thread_key: null, reply_to: null, event_id: null, work_item_id: null, decision_id: null, created: Date.now() - 60000, sent: null, purged: null, basis: null, history: null, open_url: null, turn: "m1",
    handling: { state: out === "draft" ? "drafted" : out === "sent" ? "answered" : "skipped", label: "", reason: "", error: null, item: null, decision: out === "draft" ? "dc1" : null } },
  { id: "cm_out", space_id: "sp1", direction: "out", sender: { name: "Steve", party_id: null, avatar: {} }, persona_id: null, on_behalf: "persona", text: "这条消息看起来是发给林知远的，而且没写完，你是想让我帮忙处理吗？", attachments: [], mentions: [], status: out, thread_key: null, reply_to: null, event_id: null, work_item_id: null, decision_id: out === "draft" ? "dc1" : null, created: Date.now() - 50000, sent: null, purged: null, basis: null, history: null, open_url: null, turn: "m2",
    out: { status: out, decision: out === "draft" ? "dc1" : null, error: null } },
]
let extraHistory = 0
try {
  for (const [width, theme] of [[1280, "dark"], [390, "light"]]) {
    out = "draft"; decided = []; said = []
    const page = await browser.newPage({ locale: "zh-CN", viewport: { width, height: 844 } }), errors = []
    page.on("pageerror", e => errors.push(e.message))
    await page.route("**/*", async route => {
      const u = new URL(route.request().url()); if (u.origin !== base) return route.abort()
      if (!u.pathname.startsWith("/api/")) return route.continue()
      const m = route.request().method()
      if (u.pathname === "/api/conversations") return route.fulfill({ json: { conversations: [] } })
      /* the channel switcher and a conversation's record (#243): this space's timeline */
      if (u.pathname === "/api/conversations/channels") return route.fulfill({ json: { channels: [] } })
      if (u.pathname.endsWith("/record")) return route.fulfill({ json: { records: records(extraHistory), has_more: false, next: null } })
      if (u.pathname.endsWith("/read") && m === "POST") return route.fulfill({ json: { ok: true } })
      if (u.pathname === "/api/conversations/chan%3Asp1/messages" || u.pathname === "/api/conversations/chan:sp1/messages") return route.fulfill({ json: { conversation: badge, messages: messages() } })
      if (u.pathname === "/api/decisions/dc1" && m === "POST") {
        decided.push(route.request().postDataJSON().choice)
        if (gate) await gate
        if (late) return route.fulfill({ json: { id: "dc1", status: "resolved", result: { choice: "no" } } })
        if (out !== "draft") return route.fulfill({ status: 409, json: { error: "这个决定已经处理过了" } })
        out = "discarded"; late = false
        return route.fulfill({ headers: { "x-steve-rev": "10" }, json: { id: "dc1", status: "resolved", result: { choice: "no" } } })
      }
      if (u.pathname === "/api/views") return route.fulfill({ json: { rev: 10, views: [], missing: out === "draft" ? [] : ["dc1"] } })
      if (u.pathname === "/api/chan-messages/cm_out/context") {
        if (!delayCtxMs) return route.fulfill({ status: 404, json: { error: "fixture" } })
        await new Promise((r) => setTimeout(r, delayCtxMs))
        return route.fulfill({ json: outContextPayload() })
      }
      if (u.pathname === "/api/chan-messages/cm_out/open-url") {
        if (!delayCtxMs) return route.fulfill({ status: 404, json: { error: "fixture" } })
        await new Promise((r) => setTimeout(r, 5))
        return route.fulfill({ json: { url: "https://applink.feishu.cn/client/message/open?id=om_1", provider: "feishu" } })
      }
      if (u.pathname === "/api/thread" && m === "POST") { said.push(route.request().postDataJSON().text); return route.fulfill({ json: { id: "u" + said.length } }) }
      if (u.pathname === "/api/shell") return route.fulfill({ status: 503, json: { error: "fixture" } })
      if (u.pathname === "/api/me/contact") return route.fulfill({ status: 404, json: { error: "fixture" } })
      if (u.pathname === "/api/notifications") return route.fulfill({ json: [] })
      if (u.pathname === "/api/me") return route.fulfill({ json: { user: { id: "u1", name: "Morgan", email: null, role: "member" }, version: "fixture", web_version: "fixture" } })
      throw new Error(`unexpected API ${m} ${u.pathname}`)
    })
    const q = theme === "dark" ? "?dark" : ""
    await page.goto(base + "/test/fixtures/decision-source.html" + q)
    await page.locator("[data-chan-out-decision='dc1']").waitFor()
    // the IM page reads as the chat itself: no main-chat follow-up chips or inline send buttons
    assert.equal(await page.locator("[data-ask-opt]").count(), 0)
    // sending is approved on the 待处理 card, which shows the text that would go out and any warning
    assert.equal(await page.locator("[data-chan-out-send]").count(), 0)
    await page.locator("[data-chan-out-review]").waitFor()
    if (shots) await page.screenshot({ path: `${shots}/conv-draft-${width}-${theme}.png` })
    // 不发出, clicked twice while the first is on its way: one answer
    let unblock; gate = new Promise((r) => { unblock = r })
    const discard = page.locator("[data-chan-out-discard]")
    await discard.click()
    await page.waitForFunction(() => document.querySelector("[data-chan-out-discard]")?.disabled === true)
    await discard.click({ force: true }).catch(() => {})
    unblock(); gate = null
    await page.locator("[data-chan-out='discarded']").waitFor()
    assert.equal(await page.locator("[data-chan-out-decision]").count(), 0)
    assert.deepEqual(decided, ["no"], "answered once")
    assert.deepEqual(said, [], "nothing went to your own conversation")
    if (shots) await page.screenshot({ path: `${shots}/conv-closed-${width}-${theme}.png` })
    // a reload reads it from the Hub: still closed, no buttons
    await page.reload()
    await page.locator("[data-chan-out='discarded']").waitFor()
    assert.equal(await page.locator("[data-chan-out-decision]").count(), 0)
    assert.equal(await page.getByText("你没有发出", { exact: true }).count(), 1)
    assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), "no sideways overflow")
    // a click answered late does not cover what the Hub says now
    out = "draft"; decided = []
    await page.reload()
    let unblock2; gate = new Promise((r) => { unblock2 = r }); late = true
    await page.locator("[data-chan-out-discard]").click()
    out = "sent"
    await page.evaluate(() => window.dispatchEvent(new Event("fixture-reload")))
    await page.waitForFunction(() => !!document.querySelector('[data-msg="cm_out"]') && !document.querySelector('[data-chan-out]') && !document.querySelector('[data-chan-out-decision]'))
    unblock2(); gate = null
    await page.waitForTimeout(300)
    assert.equal(await page.locator("[data-chan-out]").count(), 0, "the Hub's sent status stays clean without falling back to discarded")
    out = "discarded"; late = false

    // in-conversation draft tier (`tier === "draft"`): ConversationDraft owns it once, no duplicate ImRow
    out = "draft"; decided = []
    await page.goto(base + "/test/fixtures/decision-source.html?draft" + (q ? "&dark" : ""))
    await page.locator("[data-conversation-draft='dc1']").waitFor()
    assert.equal(await page.locator("[data-chan-out-decision='dc1']").count(), 0)
    assert.equal(await page.locator("[data-msg='cm_out']").count(), 0)
    assert.equal(await page.locator("[data-msg='cm_in'] [data-handling]").count(), 0)
    await page.locator("[data-draft-skip]").click()
    await page.locator("[data-conversation-draft='dc1']").waitFor({ state: "detached" })
    assert.deepEqual(decided, ["no"], "draft bubble discarded once")
    await page.evaluate(() => window.dispatchEvent(new Event("fixture-reload")))
    await page.locator("[data-chan-out='discarded']").waitFor()

    // #5: delayed OutContext + open-url growth on an overflowing timeline must keep [data-draft-send] inside the scroll viewport
    delayCtxMs = 150
    extraHistory = 14
    for (let run = 0; run < 3; run++) {
      // Case A: open when draft is already open
      out = "draft"; decided = []
      await page.goto(base + "/test/fixtures/decision-source.html?draft" + (q ? "&dark" : ""))
      await page.locator("[data-conversation-draft='dc1'] [data-out-context]").waitFor()
      await page.evaluate(() => new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r))))
      const boxA = await page.evaluate(() => {
        const s = document.querySelector("[data-chat-scroll]")?.getBoundingClientRect()
        const b = document.querySelector("[data-draft-send]")?.getBoundingClientRect()
        return s && b ? { scrollerBottom: s.bottom, sendBottom: b.bottom } : null
      })
      assert.ok(boxA && boxA.sendBottom <= boxA.scrollerBottom + 1, `initial draft send clipped at ${width} run ${run}: ${JSON.stringify(boxA)}`)

      // Case B: open conversation first, then draft arrives later
      await page.goto(base + "/test/fixtures/decision-source.html" + q)
      await page.locator("[data-msg='cm_out']").waitFor()
      await page.evaluate(() => window.dispatchEvent(new Event("fixture-push-draft")))
      await page.locator("[data-conversation-draft='dc1'] [data-out-context]").waitFor()
      await page.evaluate(() => new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r))))
      const boxB = await page.evaluate(() => {
        const s = document.querySelector("[data-chat-scroll]")?.getBoundingClientRect()
        const b = document.querySelector("[data-draft-send]")?.getBoundingClientRect()
        return s && b ? { scrollerBottom: s.bottom, sendBottom: b.bottom } : null
      })
      assert.ok(boxB && boxB.sendBottom <= boxB.scrollerBottom + 1, `late draft send clipped at ${width} run ${run}: ${JSON.stringify(boxB)}`)
    }
    delayCtxMs = 0
    extraHistory = 0

    // your own conversation: one click answers once, the options are gone afterwards
    await page.goto(base + "/test/fixtures/decision-source.html?main" + (q ? "&dark" : ""))
    const opt = page.locator("[data-ask-opt='这条是发给林知远的，我不用处理']")
    await opt.waitFor()
    await opt.dblclick()
    await page.waitForFunction(() => !document.querySelector("[data-ask-opt]"))
    assert.deepEqual(said, ["这条是发给林知远的，我不用处理"], "sent once")
    if (shots) await page.screenshot({ path: `${shots}/main-answered-${width}-${theme}.png` })
    assert.deepEqual(errors, [])
    await page.close()
  }
  console.log("decision-source: ok")
} finally { await browser.close() }
