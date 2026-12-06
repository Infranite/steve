/* What the IM page (#706) says under a message, on one chat of your own account: a skip of your own trigger says why, a
 * skip of someone else's says nothing; a draft waits for you; a send the channel refused or may have made says so with
 * its reason; a sent message says nothing. No request reaches a Hub. */
import assert from "node:assert/strict"
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright")
const browser = await chromium.launch({ headless: true, ...(process.env.PLAYWRIGHT_EXECUTABLE ? { executablePath: process.env.PLAYWRIGHT_EXECUTABLE } : {}) })
const base = process.env.STEVE_TEST_WEB || "http://127.0.0.1:5193"
const now = Date.now(), min = 60_000
const PNG = Buffer.from("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==", "base64")
const refusal = "ext_ws target_forbidden (-32016)"
const badge = { space: "chan:sp_states", space_id: "sp_states", name: "我和李雷", provider: "飞书", dm: true, kind: "dm", system: "feishu", member_count: 2, mode: "self", has_external: false, connection: "con_me", open_url: null }
const me = { name: "我", party_id: "p_me" }, lei = { name: "李雷", party_id: "p_lei" }
const rec = (id, at, direction, sender, text, more = {}) => ({ id, space_id: "sp_states", direction, sender, persona_id: null, on_behalf: "none", text, attachments: [], mentions: [], status: direction === "in" ? "received" : "sent", thread_key: null, reply_to: null, event_id: null, work_item_id: null, decision_id: null, created: now - at * min, sent: null, purged: null, basis: null, history: null, open_url: null, turn: null, ...more })
const h = (state, more = {}) => ({ state, label: "", reason: "", error: null, item: null, decision: null, ...more })
const records = [
  rec("in_skip_mine", 26, "in", me, "/bot synthetic skip", { handling: h("skipped", { label: "不需要回复：没有明确的请求", reason: "起草器：没有明确的请求" }) }),
  rec("in_skip_other", 25, "in", lei, "好的，收到", { handling: h("skipped", { label: "不需要回复", reason: "起草器：只是寒暄" }) }),
  rec("in_video", 24, "in", lei, "[video]", { attachments: [{ type: "video", key: "v1" }] }),
  rec("in_audio", 23, "in", lei, "[语音]", { attachments: [{ type: "audio", key: "a1" }] }),
  rec("in_ok_img", 22, "in", lei, "[OK]", { attachments: [{ type: "image", name: "ok.png", url: "/api/chan-messages/in_ok_img/resources/0" }] }),
  rec("in_todo_file", 21, "in", lei, "[TODO]", { attachments: [{ type: "file", name: "todo.txt", url: "/api/chan-messages/in_todo_file/resources/0" }] }),
  rec("in_img_placeholder", 20, "in", lei, "[image]", { attachments: [{ type: "image", name: "photo.png", url: "/api/chan-messages/in_img_placeholder/resources/0" }] }),
  rec("in_draft", 19, "in", me, "/bot draft synthetic answer", { decision_id: "dec_draft", handling: h("drafted", { decision: "dec_draft" }) }),
  rec("in_esc_draft", 18, "in", lei, "下午变更窗口确认一下？", { decision_id: "dec_esc", handling: h("drafted", { decision: "dec_esc", out_message_id: "out_esc_draft" }) }),
  rec("out_esc_draft", 17, "out", me, "确认，定在 15:00。", { on_behalf: "proxy", status: "draft", decision_id: "dec_esc", out: { status: "draft", decision: "dec_esc", error: null } }),
  rec("out_blocked", 16, "out", me, "这条发不出去", { on_behalf: "proxy", out: { status: "blocked", decision: "dec_blk", error: refusal } }),
  rec("out_unknown", 15, "out", me, "这条可能发出去了", { on_behalf: "proxy", out: { status: "unknown", decision: "dec_unk", error: null } }),
  rec("in_orphan_fail", 11, "in", lei, "账号移除前的回复", { handling: h("failed", { error: "账号已移除", out_message_id: "out_orphan_fail" }) }),
  rec("out_orphan_fail", 10, "out", me, "孤立失败消息", { on_behalf: "proxy", status: "failed", out: { status: "failed", decision: null, error: null } }),
  rec("in_orphan_blocked", 9, "in", lei, "退群前的回复", { handling: h("blocked", { error: "无法发送", out_message_id: "out_orphan_blocked" }) }),
  rec("out_orphan_blocked", 8, "out", me, "孤立拦截消息", { on_behalf: "proxy", status: "failed", out: { status: "blocked", decision: null, error: null } }),
  rec("in_orphan_unknown", 7, "in", lei, "未知结果孤立回复", { handling: h("unknown", { error: "超时未确认", out_message_id: "out_orphan_unknown" }) }),
  rec("out_orphan_unknown", 6, "out", me, "孤立未知消息", { on_behalf: "proxy", status: "unknown", out: { status: "unknown", decision: null, error: null } }),
  rec("in_unshown_fail", 5, "in", lei, "外发记录已分页移走", { handling: h("failed", { error: "网络超时", out_message_id: "out_paged_out" }) }),
  rec("out_sent", 4, "out", me, "这条发出去了", { on_behalf: "proxy", out: { status: "sent", decision: null, error: null } }),
]
const channels = [{ connection: "con_me", name: "我的飞书", provider: "飞书", mode: "self", status: "ok", conversations: 1, unread: 0 }]
let checks = 0
try {
  for (const width of [390, 1280]) {
    const page = await browser.newPage({ locale: "zh-CN", viewport: { width, height: 900 }, reducedMotion: "reduce" })
    page.setDefaultTimeout(12000)
    const errors = []
    page.on("pageerror", (e) => errors.push(e.message))
    await page.route("**/*", async (route) => {
      const req = route.request(), u = new URL(req.url())
      if (u.origin !== base) return route.abort()
      if (!u.pathname.startsWith("/api/")) return route.continue()
      const p = decodeURIComponent(u.pathname)
      if (p === "/api/conversations/channels") return route.fulfill({ json: { channels } })
      if (p === "/api/conversations/chan:sp_states/messages") return route.fulfill({ json: { conversation: badge, messages: [] } })
      if (p === "/api/conversations/chan:sp_states/record") return route.fulfill({ json: { records, has_more: false, next: null } })
      if (p === "/api/conversations/chan:sp_states/read" && req.method() === "POST") return route.fulfill({ json: { ok: true } })
      if (/^\/api\/chan-messages\/[^/]+\/resources\/0$/.test(p)) return route.fulfill({ status: 200, contentType: "image/png", body: PNG })
      if (p === "/api/conversations") return route.fulfill({ json: { conversations: [{ ...badge, count: records.length, last: now - 4 * min, last_text: "这条发出去了", last_author: "me", closed: false, unread: 0 }], total: 1, has_more: false, next_offset: null } })
      if (req.method() !== "GET") return route.fulfill({ status: 405, json: { error: "fixture forbids writes" } })
      return route.fulfill({ status: 404, json: { error: "fixture" } })
    })
    await page.goto(base + "/test/fixtures/channel-states.html")
    const msg = (id) => page.locator(`[data-msg="${id}"]`)
    await msg("out_sent").waitFor()
    // your own trigger that Steve let pass says so and why (without duplicate phrase or internal "起草器"); someone else's says nothing
    assert.equal(await msg("in_skip_mine").getAttribute("data-im-side"), "me")
    const skipMineText = await msg("in_skip_mine").locator('[data-handling="skipped"]').innerText()
    assert.match(skipMineText, /已跳过.*不需要回复：没有明确的请求/s)
    assert.equal(skipMineText.includes("起草器"), false)
    assert.equal(skipMineText.split("没有明确的请求").length - 1, 1)
    assert.equal(await msg("in_skip_other").getAttribute("data-im-side"), "them")
    assert.equal(await msg("in_skip_other").locator("[data-handling]").count(), 0)
    // #3: keep bracketed text unless it is a known placeholder for a rendered attachment
    assert.equal(await msg("in_video").locator("[data-im-bubble]").innerText(), "[video]")
    assert.ok((await msg("in_video").locator("[data-im-bubble]").boundingBox()).height > 10)
    assert.equal(await msg("in_audio").locator("[data-im-bubble]").innerText(), "[语音]")
    assert.ok((await msg("in_audio").locator("[data-im-bubble]").boundingBox()).height > 10)
    assert.ok((await msg("in_ok_img").locator("[data-im-bubble]").innerText()).includes("[OK]"))
    assert.ok((await msg("in_todo_file").locator("[data-im-bubble]").innerText()).includes("[TODO]"))
    assert.equal((await msg("in_img_placeholder").locator("[data-im-bubble]").innerText()).includes("[image]"), false)
    // a draft without a visible outbound bubble waits on the source message
    assert.match(await msg("in_draft").locator('[data-handling="drafted"]').innerText(), /仅起草，未发送/)
    await msg("in_draft").locator('[data-handling-decision="dec_draft"]').waitFor()
    // #9: escalated draft with an outbound draft bubble does NOT duplicate on the source message and is NOT marked "Steve 以你的身份发出"
    assert.equal(await msg("in_esc_draft").locator("[data-handling]").count(), 0)
    assert.equal(await msg("out_esc_draft").locator("[data-im-as-you]").count(), 0)
    await msg("out_esc_draft").locator('[data-chan-out-decision="dec_esc"] [data-chan-out-review]').waitFor()
    // #8 & #9: refused / unconfirmed sends keep "去处理…" and do NOT show "Steve 以你的身份发出"; sent proxy reply DOES show it
    assert.match(await msg("out_blocked").locator('[data-chan-out="blocked"]').innerText(), /渠道限制，未发送.*target_forbidden \(-32016\)/s)
    await msg("out_blocked").locator('[data-chan-out-decision="dec_blk"] [data-chan-out-review]').waitFor()
    assert.equal(await msg("out_blocked").locator("[data-im-as-you]").count(), 0)
    assert.match(await msg("out_unknown").locator('[data-chan-out="unknown"]').innerText(), /可能已经发出，正在核对/)
    await msg("out_unknown").locator('[data-chan-out-decision="dec_unk"] [data-chan-out-review]').waitFor()
    assert.equal(await msg("out_unknown").locator("[data-im-as-you]").count(), 0)
    // orphaned outbound fail/blocked/unknown rows with decision=null, error=null still hide the source message HandlingLine
    assert.equal(await msg("in_orphan_fail").locator("[data-handling]").count(), 0)
    assert.match(await msg("out_orphan_fail").locator('[data-chan-out="failed"]').innerText(), /没有发出去/)
    assert.equal(await msg("out_orphan_fail").locator("[data-chan-out-decision]").count(), 0)
    assert.equal(await msg("in_orphan_blocked").locator("[data-handling]").count(), 0)
    assert.match(await msg("out_orphan_blocked").locator('[data-chan-out="blocked"]').innerText(), /渠道限制，未发送/)
    assert.equal(await msg("out_orphan_blocked").locator("[data-chan-out-decision]").count(), 0)
    assert.equal(await msg("in_orphan_unknown").locator("[data-handling]").count(), 0)
    assert.match(await msg("out_orphan_unknown").locator('[data-chan-out="unknown"]').innerText(), /可能已经发出，正在核对/)
    assert.equal(await msg("out_orphan_unknown").locator("[data-chan-out-decision]").count(), 0)
    // when the outbound row is not in the visible window, the source message HandlingLine stays visible
    assert.equal(await msg("in_unshown_fail").locator('[data-handling="failed"]').count(), 1)
    assert.equal(await msg("out_sent").locator("[data-chan-out]").count(), 0)
    await msg("out_sent").locator("[data-im-as-you]").waitFor()
    assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth))
    assert.deepEqual(errors, [])
    checks++
    await page.close()
  }
  assert.equal(checks, 2)
  console.log("channel states: own skip, others' skip, draft, blocked, unknown and sent pass on the IM page at 390/1280 px")
} finally { await browser.close() }
