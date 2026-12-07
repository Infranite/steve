/* A channel conversation in 对话 (#243, #706), on the IM page against a fixture-only API: the platform tabs, the chat's
 * whole record laid out as the chat (each message once, by time, on its side), what Steve did with a message only where it
 * changes something (a failed trigger word with its reason and the way to your own conversation, a handoff, a card
 * waiting, a send that failed), earlier pages, the read marker, the tab leading to its account's chats every time and
 * the identity switch. No request reaches a Hub. */
import assert from "node:assert/strict"
import { mkdirSync } from "node:fs"
import { settle } from "./settle.mjs"
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright")
const browser = await chromium.launch({ headless: true, ...(process.env.PLAYWRIGHT_EXECUTABLE ? { executablePath: process.env.PLAYWRIGHT_EXECUTABLE } : {}) })
const base = process.env.STEVE_TEST_WEB || "http://127.0.0.1:5193"
const shots = process.env.STEVE_TEST_SHOTS
if (shots) mkdirSync(shots, { recursive: true })

const now = Date.now(), min = 60_000
const badge = { space: "chan:sp_ops", space_id: "sp_ops", name: "运维群", provider: "飞书", dm: false, kind: "group", system: "feishu", member_count: 6, mode: "bot", has_external: false, connection: "con_bot", open_url: "https://applink.feishu.cn/client/chat/open?openChatId=oc_ops" }
const chan = (id, created, direction, sender, text, more = {}) => ({ id, space_id: "sp_ops", direction, sender: { name: sender, party_id: null }, persona_id: null, on_behalf: "none", text, attachments: [], mentions: [], status: direction === "in" ? "received" : "sent", thread_key: null, reply_to: null, event_id: null, work_item_id: null, decision_id: null, created, sent: null, purged: null, basis: null, history: null, open_url: badge.open_url, turn: null, ...more })
const h = (state, more = {}) => ({ state, label: "", reason: "", error: null, item: null, decision: null, ...more })
const page1 = [
  chan("cm_lunch", now - 50 * min, "in", "韩梅梅", "我先去吃饭", { handling: h("recorded", { label: "没有匹配的规则，只记录" }) }),
  chan("cm_short", now - 45 * min, "in", "李雷", "在吗？", { turn: "t_short", handling: h("answered") }),
  chan("cm_short_out", now - 44 * min, "out", "值班小运", "在的，有什么事？", { turn: "s_short", out: { status: "sent", decision: null, error: null } }),
  chan("cm_in1", now - 40 * min, "in", "李雷", "部署挂了怎么办", { turn: "t1", handling: h("answered") }),
  chan("cm_out1", now - 39 * min, "out", "值班小运", "先看部署日志，再按回滚手册处理。", { turn: "s1", out: { status: "sent", decision: null, error: null } }),
  chan("cm_out_persona", now - 38 * min, "out", "值班小运", "审批通过，已同步值班同学跟进。", { persona_id: "per_0123456789abcdef", on_behalf: "persona", out: { status: "sent", decision: null, error: null } }),
  chan("cm_q1", now - 35 * min, "in", "李雷", "接口超时怎么查", { turn: "tq1", handling: h("answered") }),
  chan("cm_q2", now - 34 * min, "in", "韩梅梅", "数据库连接池满了吗", { turn: "tq2", handling: h("answered") }),
  chan("cm_a1_out", now - 33 * min, "out", "值班小运", "先看网关和上游延迟。", { turn: "sa1", out: { status: "sent", decision: null, error: null } }),
  chan("cm_a2_out", now - 32 * min, "out", "值班小运", "连接池占用 60%，未满。", { turn: "sa2", out: { status: "sent", decision: null, error: null } }),
  chan("cm_ai", now - 20 * min, "in", "你", "/ai 看下我现在的磁盘情况", { handling: h("failed", { error: "会话没有启动：模型服务暂时不可用", main_turn: "tm_ai" }) }),
  chan("cm_skip_disc", now - 15 * min, "in", "你", "/steve 你知道我是谁吗", {
    handling: h("skipped", {
      skip: {
        code: "disclosure_nothing_left",
        stage: "disclosure",
        audience_summary: "「测试群」的 0 位成员",
        audience_external: false,
        audience_member_count: 0,
        flagged_spans: [{ text: "内部配置细节", reason: "超出受众可见范围" }],
        draft_text: "这是仅在 Steve 可见的原草稿。",
        actions: ["draft_for_approval", "inspect_space"],
        source_message_id: "cm_skip_disc",
      },
    }),
  }),
  chan("cm_item", now - 10 * min, "in", "李雷", "帮忙把回滚手册更新一下", { handling: h("item", { item: "ST-12" }) }),
  chan("cm_wait", now - 5 * min, "in", "韩梅梅", "明天的发布还按计划吗？", { handling: h("waiting", { decision: "dec_1" }) }),
  chan("cm_late", now - 2 * min, "out", "值班小运", "收到，稍后回复。", { out: { status: "failed", decision: "dec_2", error: "发到「运维群」的消息没有发出去：飞书暂时不可用" } }),
]
const page0 = [chan("cm_old", now - 26 * 60 * min, "in", "李雷", "上周的值班表发一下", { handling: h("skipped", { label: "不需要回复", reason: "起草器：已经有人回答了" }) })]
const olderRemote = chan("cm_remote_old", now - 9 * 24 * 60 * min, "in", "韩梅梅", "九天前的归档消息", { handling: h("recorded") })
const stepOf = (why, toolDesc) => ({ ms: 1000, route: { kind: "answer", title: "", bot: "steve", project: null, tags: [], newTags: [], why, model: null, fallback: false, ms: 100 }, tools: [{ name: "Read", kind: "read", description: toolDesc, status: "ok", ms: 40 }] })
const messages = [
  { id: "t_short", author: "me", text: "在吗？", created: now - 45 * min + 1, space: "chan:sp_ops", meta: { chan: { message: "cm_short", sender: "李雷", space: "sp_ops" } } },
  { id: "s_short", author: "steve", text: "在的，有什么事？", created: now - 44 * min - 1, space: "chan:sp_ops", meta: { origin: "t_short", chan_out: { message: "cm_short_out", status: "sent", decision: null }, steps: stepOf("确认值班在线", "查看值班状态") } },
  { id: "t1", author: "me", text: "部署挂了怎么办", created: now - 40 * min + 1, space: "chan:sp_ops", meta: { chan: { message: "cm_in1", sender: "李雷", space: "sp_ops" } }, reaction: { state: "done", emoji: "DONE", as_user: false, error: null, updated: now }, channel_message: page1[3] },
  { id: "s1", author: "steve", text: "先看部署日志，再按回滚手册处理。", created: now - 39 * min - 1, space: "chan:sp_ops", meta: { origin: "t1", chan_out: { message: "cm_out1", status: "sent", decision: null } } },
  { id: "tq1", author: "me", text: "接口超时怎么查", created: now - 35 * min + 1, space: "chan:sp_ops", meta: { chan: { message: "cm_q1", sender: "李雷", space: "sp_ops" } } },
  { id: "tq2", author: "me", text: "数据库连接池满了吗", created: now - 34 * min + 1, space: "chan:sp_ops", meta: { chan: { message: "cm_q2", sender: "韩梅梅", space: "sp_ops" } } },
  { id: "sa1", author: "steve", text: "先看网关和上游延迟。", created: now - 33 * min - 1, space: "chan:sp_ops", meta: { origin: "tq1", chan_out: { message: "cm_a1_out", status: "sent", decision: null }, steps: stepOf("排查接口超时", "检查网关延迟") } },
  { id: "sa2", author: "steve", text: "连接池占用 60%，未满。", created: now - 32 * min - 1, space: "chan:sp_ops", meta: { origin: "tq2", chan_out: { message: "cm_a2_out", status: "sent", decision: null }, steps: stepOf("检查连接池", "读取连接池指标") } },
]
const longBadge = { ...badge, space: "chan:sp_long", space_id: "sp_long", name: "长日志群" }
const longText = Array.from({ length: 70 }, (_, i) => `第 ${i + 1} 行：日志摘要输出，用于验证展开长消息时视图停在当前阅读位置。`).join("\n")
const longRecords = [
  chan("cm_long_1", now - 10 * min, "in", "李雷", "日志在下面", { space_id: "sp_long" }),
  chan("cm_long_big", now - 2 * min, "in", "韩梅梅", longText, { space_id: "sp_long" }),
]
const offBadge = { ...badge, space: "chan:sp_off", space_id: "sp_off", name: "已断开群", connection: null, open_url: null }
const pinRaceBadge = { ...badge, space: "chan:sp_pin_race", space_id: "sp_pin_race", name: "置底竞态群" }
const pinRaceRecords = Array.from({ length: 16 }, (_, i) => chan(`cm_pr_${i}`, now - (30 - i) * min, "in", "李雷", `第 ${i} 行消息\n第二行撑开高度用于测试向上滚动`, { space_id: "sp_pin_race" }))
const pinRaceOld = chan("cm_pr_old", now - 100 * min, "in", "韩梅梅", "早期旧消息", { space_id: "sp_pin_race" })
const jumpRaceBadge = { ...badge, space: "chan:sp_jump_race", space_id: "sp_jump_race", name: "跳回最新群" }
const channels = [
  { connection: "con_bot", name: "值班小运", provider: "飞书", mode: "bot", status: "ok", conversations: 3, unread: 2 },
  { connection: "con_me", name: "我的飞书", provider: "飞书", mode: "self", status: "ok", conversations: 12, unread: 1 },
]
const row = (space, name, more = {}) => ({ ...badge, space: "chan:" + space, space_id: space, name, count: 0, last: now - min, last_text: "最近一条", last_author: "me", closed: false, unread: 0, ...more })

let checks = 0
try {
  for (const width of [1280, 390]) {
    const page = await browser.newPage({ viewport: { width, height: 900 }, locale: "zh-CN", reducedMotion: "reduce" })
    page.setDefaultTimeout(12000)
    const errors = [], reads = [], lists = [], promoted = [], recordQueries = []
    let jumpRecordCalls = 0
    let staleOlderRequested = false
    let releaseStaleOlder
    const staleOlderGate = new Promise((resolve) => { releaseStaleOlder = resolve })
    let markStaleOlderFulfilled
    const staleOlderFulfilled = new Promise((resolve) => { markStaleOlderFulfilled = resolve })
    let postResetOlderQueries = 0
    page.on("pageerror", (e) => errors.push(e.message))
    await page.route("**/*", async (route) => {
      const req = route.request(), u = new URL(req.url())
      if (u.origin !== base) return route.abort()
      if (!u.pathname.startsWith("/api/")) return route.continue()
      const p = decodeURIComponent(u.pathname)
      if (p === "/api/chan-messages/cm_skip_disc/draft-skipped" && req.method() === "POST") {
        promoted.push("cm_skip_disc")
        return route.fulfill({ json: { message_id: "cm_draft_promoted", decision_id: "dec_promoted", status: "draft" } })
      }
      if (p === "/api/conversations/channels") return route.fulfill({ json: { channels } })
      if (p === "/api/conversations/chan:sp_ops/messages") return route.fulfill({ json: { conversation: badge, messages } })
      if (p === "/api/conversations/chan:sp_ops/record") {
        recordQueries.push(u.searchParams.toString())
        if (u.searchParams.get("include_remote") === "true") {
          return route.fulfill({ json: { records: [olderRemote], has_more: false, next: null, remote_more: false, remote_next: null, history_end: true, remote_status: "exhausted" } })
        }
        const older = u.searchParams.get("before_id") === "cm_lunch"
        return route.fulfill({
          json: older
            ? { records: page0, has_more: false, next: null, remote_more: true, remote_next: { before_ms: page0[0].created }, history_end: false, remote_status: "idle" }
            : { records: page1, has_more: true, next: { before: page1[0].created, before_id: "cm_lunch" } },
        })
      }
      if (p === "/api/conversations/chan:sp_long/messages") return route.fulfill({ json: { conversation: longBadge, messages: [] } })
      if (p === "/api/conversations/chan:sp_long/record") return route.fulfill({ json: { records: longRecords, has_more: false, next: null } })
      if (p === "/api/conversations/chan:sp_pin_race/messages") return route.fulfill({ json: { conversation: pinRaceBadge, messages: [] } })
      if (p === "/api/conversations/chan:sp_pin_race/record") {
        const isOlder = u.searchParams.get("before_id") === "cm_pr_0"
        return route.fulfill({
          json: isOlder
            ? { records: [pinRaceOld], has_more: false, next: null, history_end: true }
            : { records: pinRaceRecords, has_more: true, next: { before: pinRaceRecords[0].created, before_id: "cm_pr_0" } },
        })
      }
      if (p === "/api/conversations/chan:sp_jump_race/messages") return route.fulfill({ json: { conversation: jumpRaceBadge, messages: [] } })
      if (p === "/api/conversations/chan:sp_jump_race/record") {
        const beforeId = u.searchParams.get("before_id")
        if (beforeId === "cm_jr_2") {
          staleOlderRequested = true
          await staleOlderGate
          await route.fulfill({
            json: {
              records: [chan("cm_jr_old_stale", now - 200 * min, "in", "韩梅梅", "不应该出现的中途断层消息", { space_id: "sp_jump_race" })],
              has_more: false,
              next: null,
              remote_more: false,
              remote_next: null,
              history_end: true,
              remote_status: "exhausted",
            },
          })
          markStaleOlderFulfilled()
          return
        }
        if (beforeId === "cm_jr_501") {
          postResetOlderQueries++
          return route.fulfill({
            json: {
              records: [chan("cm_jr_500", now - 3 * min, "in", "李雷", "重置后的正常上一页", { space_id: "sp_jump_race" })],
              has_more: false,
              next: null,
              history_end: true,
            },
          })
        }
        jumpRecordCalls++
        if (jumpRecordCalls === 1) {
          return route.fulfill({
            json: {
              records: [
                chan("cm_jr_2", now - 20 * min, "in", "李雷", "旧锚点窗口 1", { space_id: "sp_jump_race" }),
                chan("cm_jr_3", now - 19 * min, "in", "韩梅梅", "旧锚点窗口 2", { space_id: "sp_jump_race" }),
              ],
              has_more: true,
              next: { before: now - 20 * min, before_id: "cm_jr_2" },
              has_newer: true,
              newer: { after: now - 19 * min, after_id: "cm_jr_3" },
            },
          })
        }
        return route.fulfill({
          json: {
            records: [
              chan("cm_jr_501", now - 2 * min, "in", "李雷", "最新窗口 1", { space_id: "sp_jump_race" }),
              chan("cm_jr_502", now - min, "in", "韩梅梅", "最新窗口 2", { space_id: "sp_jump_race" }),
            ],
            has_more: true,
            next: { before: now - 2 * min, before_id: "cm_jr_501" },
            has_newer: false,
            newer: null,
          },
        })
      }
      if (p === "/api/conversations/chan:sp_off/messages") return route.fulfill({ json: { conversation: offBadge, messages: [] } })
      if (p === "/api/conversations/chan:sp_off/record") {
        return route.fulfill({
          json: {
            records: [
              chan("cm_off_sys", now - 2 * min, "in", "系统消息", "[system] Feishu system message", {
                space_id: "sp_off",
                kind: "system_notice",
                content_v2: {
                  blocks: [
                    {
                      type: "unsupported",
                      unsupported: {
                        platform_type: "system",
                        category: "system",
                        summary: "Feishu system message",
                      },
                    },
                  ],
                  plain_fallback: "[system] Feishu system message",
                  provenance: { fidelity: { kind: "summary_only" } },
                },
              }),
              chan("cm_off1", now - min, "in", "李雷", "断开前留存的消息", { space_id: "sp_off" }),
            ],
            has_more: false,
            next: null,
          },
        })
      }
      if (p.endsWith("/read") && req.method() === "POST") { reads.push(req.postDataJSON().at); return route.fulfill({ json: { ok: true } }) }
      if (p === "/api/conversations") {
        const conn = u.searchParams.get("connection") ?? ""
        lists.push(conn)
        const data = conn === "con_me"
          ? [
              row("sp_dm", "李雷", { dm: true, kind: "dm", mode: "self", connection: "con_me", unread: 1, last_author: "other", last_sender_name: "李雷", last_text: "明天见" }),
              row("sp_ops", "运维群", { unread: 0, connection: "con_bot", last_author: "me", last_sender_name: null, last_text: "我来看下" }),
              row("sp_proxy", "值班群", { unread: 0, connection: "con_me", last_author: "steve", last_sender_name: null, last_text: "已代发确认" }),
            ]
          : conn === "con_bot"
            ? [
                row("sp_ops", "运维群", { unread: 2, last_author: "other", last_sender_name: "告警机器人", last_text: "[P1] CPU > 95%" }),
                row("sp_rel", "发布群", { unread: 120, last_author: "steve", last_sender_name: "值班小运", last_text: "巡检正常" }),
              ]
            : [
                row("sp_ops", "运维群", { unread: 2, last_author: "other", last_sender_name: "告警机器人", last_text: "[P1] CPU > 95%" }),
                row("sp_off", "已断开群", { connection: null, last_author: "other", last_sender_name: null, last_text: "断开前留存的消息" }),
              ]
        return route.fulfill({ json: { conversations: data, total: data.length, has_more: false, next_offset: null } })
      }
      if (req.method() !== "GET") return route.fulfill({ status: 405, json: { error: "fixture forbids writes" } })
      return route.fulfill({ status: 404, json: { error: "fixture" } })
    })
    const fits = async () => assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), `no sideways scroll at ${width}`)
    const shot = async (name) => { if (shots) await page.screenshot({ path: `${shots}/channel-record-${name}-${width}.png` }) }
    try {
      await page.goto(base + "/test/fixtures/chat-layout.html?conv=chan:sp_ops")
      // the tabs: Steve, then one per platform named by the identity in use (both accounts are 飞书: one tab, an identity switch), plus All channels
      const tabs = page.locator("[data-channel-tabs]")
      await tabs.waitFor()
      assert.deepEqual(await tabs.locator("[data-channel]").allInnerTexts(), ["Steve", "飞书 · 值班小运\n2", "全部渠道"])
      assert.equal(await tabs.locator('[data-channel="con_bot"]').getAttribute("aria-current"), "page")
      assert.equal(await tabs.locator('[data-channel="steve"]').getAttribute("href"), "#/")
      assert.equal(await tabs.locator('[data-channel="all"]').getAttribute("href"), "#/im")
      const headerGeo = await page.evaluate(() => {
        const header = document.querySelector("[data-chat-header]")
        const tabsEl = document.querySelector("[data-channel-tabs]")
        const heroEl = document.querySelector("[data-hero]")
        const railEl = document.querySelector("[data-rail-toggle]")
        const dotEl = document.querySelector("[data-hero-status-dot]")
        const hr = header?.getBoundingClientRect()
        const tr = tabsEl?.getBoundingClientRect()
        const her = heroEl?.getBoundingClientRect()
        const rr = railEl?.getBoundingClientRect()
        return {
          insideHeader: Boolean(header && tabsEl && header.contains(tabsEl)),
          headerH: hr?.height ?? 0,
          headerTop: hr?.top ?? 0,
          headerBottom: hr?.bottom ?? 0,
          headerRight: hr?.right ?? 0,
          tabsTop: tr?.top ?? 0,
          tabsBottom: tr?.bottom ?? 0,
          tabsRight: tr?.right ?? 0,
          heroBottom: her?.bottom ?? 0,
          railTop: rr?.top ?? 0,
          railLeft: rr?.left ?? 0,
          railW: rr?.width ?? 0,
          railScrollW: railEl?.scrollWidth ?? 0,
          railClientW: railEl?.clientWidth ?? 0,
          railRight: rr?.right ?? 0,
          hasDot: Boolean(dotEl),
        }
      })
      assert.equal(headerGeo.insideHeader, true, "ChannelTabs must live inside [data-chat-header]")
      assert.equal(headerGeo.hasDot, true, "Hero must render avatar status dot")
      if (width >= 640) {
        assert.ok(headerGeo.headerH <= 54, `desktop merged header height=${headerGeo.headerH} > 54`)
        assert.ok(headerGeo.tabsTop >= headerGeo.headerTop - 1 && headerGeo.tabsBottom <= headerGeo.headerBottom + 1, `tabs must align inside desktop header: ${JSON.stringify(headerGeo)}`)
        assert.ok(headerGeo.railW > 0 && headerGeo.railScrollW <= headerGeo.railClientW + 1, `rail toggle must not clip: ${JSON.stringify(headerGeo)}`)
        assert.ok(headerGeo.tabsRight <= headerGeo.railLeft + 1 && headerGeo.railRight <= headerGeo.headerRight + 1, `rail toggle must not overlap tabs or overflow header: ${JSON.stringify(headerGeo)}`)
        await tabs.locator('[data-channel="steve"]').focus()
        const tabStops = []
        for (let step = 0; step < 3; step += 1) {
          await page.keyboard.press("Tab")
          tabStops.push(await page.evaluate(() => document.activeElement?.getAttribute("data-channel") ?? (document.activeElement?.hasAttribute("data-channel-identity") ? "identity" : "")))
        }
        assert.deepEqual(tabStops, ["con_bot", "identity", "all"], `keyboard Tab must traverse channel tabs and identity menu: ${JSON.stringify(tabStops)}`)
      } else {
        assert.ok(headerGeo.headerH > 54 && headerGeo.headerH <= 104, `mobile header must wrap cleanly into 2 compact rows, got height=${headerGeo.headerH}`)
        assert.ok(headerGeo.tabsTop >= headerGeo.heroBottom - 2, `mobile tabs must wrap cleanly below Hero: ${JSON.stringify(headerGeo)}`)
        assert.ok(headerGeo.railTop < headerGeo.tabsTop, `mobile rail toggle must stay on top row: ${JSON.stringify(headerGeo)}`)
      }
      // every message of the chat by time, each once, as the chat reads: no one here is you, so all on the left
      await page.locator('[data-record="in"][data-msg="cm_ai"]').waitFor()
      assert.equal(await page.locator("[data-im-timeline]").evaluate((el) => getComputedStyle(el).maxWidth), "840px")
      // human speakers retain avatar and name; Steve's live & persona replies render as full-width body text with a11y labels
      assert.equal(await page.locator('[data-msg="cm_in1"]').getAttribute("role"), "article")
      assert.match(await page.locator('[data-msg="cm_in1"]').getAttribute("aria-label") ?? "", /李雷/)
      assert.match(await page.locator('[data-msg="cm_in1"] [data-im-sender]').innerText(), /李雷/)
      assert.equal(await page.locator('[data-msg="cm_in1"] [data-actor-avatar]').count(), 1)
      assert.match(await page.locator('[data-msg="cm_q2"] [data-im-sender]').innerText(), /韩梅梅/)
      assert.equal(await page.locator('[data-msg="cm_q2"] [data-actor-avatar]').count(), 1)
      for (const id of ["cm_out1", "cm_out_persona"]) {
        const steveRow = page.locator(`[data-msg="${id}"]`)
        assert.notEqual(await steveRow.getAttribute("data-im-steve"), null)
        assert.equal(await steveRow.getAttribute("role"), "article")
        assert.match(await steveRow.getAttribute("aria-label") ?? "", /Steve/)
        assert.equal(await steveRow.locator("[data-im-sender]").count(), 0)
        assert.equal(await steveRow.locator("[data-actor-avatar]").count(), 0)
        assert.equal(await steveRow.locator("[data-msg-time]").count(), 1)
        assert.equal(await steveRow.locator("[data-im-bubble]").evaluate((el) => getComputedStyle(el).backgroundColor), "rgba(0, 0, 0, 0)")
      }
      // Verify IM prose spans full column width without reserving width for the hidden hover strip
      const imWidthBefore = await page.locator('[data-msg="cm_out1"]').evaluate((el) => {
        const tl = el.closest("[data-im-timeline]")
        const tlRect = tl.getBoundingClientRect()
        const tlRight = tlRect.right - parseFloat(getComputedStyle(tl).paddingRight)
        const bRect = el.querySelector("[data-im-bubble]").getBoundingClientRect()
        return { bubbleRight: bRect.right, tlRight }
      })
      assert.ok(Math.abs(imWidthBefore.bubbleRight - imWidthBefore.tlRight) <= 2, `Steve IM body must use full column width: ${JSON.stringify(imWidthBefore)}`)
      // #4: cold opening #/c/chan:sp_ops never fires an unfiltered "" list request before badge.connection resolves
      assert.ok(!lists.includes(""), `unexpected unfiltered list request on cold open: ${JSON.stringify(lists)}`)
      // #2: short message's StepsBlock uses full row width instead of squishing to bubble width
      const shortProc = page.locator('[data-msg="cm_short"] [data-im-process]')
      await shortProc.waitFor()
      const procBox = await shortProc.boundingBox()
      assert.ok(procBox && procBox.width >= Math.min(260, width - 80), `short message process width=${procBox?.width} at ${width}`)
      assert.ok(procBox.height <= 64, `short message process should not wrap vertically, height=${procBox.height}`)
      // #7: interleaved questions match their own Steve answers by origin, not by position
      await page.locator('[data-msg="cm_q1"] [data-steps="sa1"]').waitFor()
      await page.locator('[data-msg="cm_q2"] [data-steps="sa2"]').waitFor()
      assert.equal(await page.getByText("部署挂了怎么办", { exact: true }).count(), 1, "a message shows once")
      assert.equal(await page.getByText("先看部署日志，再按回滚手册处理。", { exact: true }).count(), 1, "Steve's answer once")
      const order = await page.locator("[data-im-timeline] [data-msg]").evaluateAll((xs) => xs.map((x) => x.getAttribute("data-msg")))
      assert.deepEqual(order, ["cm_lunch", "cm_short", "cm_short_out", "cm_in1", "cm_out1", "cm_out_persona", "cm_q1", "cm_q2", "cm_a1_out", "cm_a2_out", "cm_ai", "cm_skip_disc", "cm_item", "cm_wait", "cm_late"])
      assert.deepEqual([...new Set(await page.locator("[data-im-timeline] [data-msg]").evaluateAll((xs) => xs.map((x) => x.getAttribute("data-im-side"))))], ["them"])
      // disclosure interception shows clear localized reason, expandable details (audience, spans, held draft), and deterministic draft action
      const skipLine = page.locator('[data-msg="cm_skip_disc"] [data-handling="skipped"]')
      await skipLine.waitFor()
      assert.match(await skipLine.innerText(), /已跳过/)
      assert.match(await skipLine.innerText(), /披露检查后未发出/)
      assert.doesNotMatch(await skipLine.innerText(), /交给对话回答/)
      await skipLine.locator("[data-skip-toggle]").click()
      const skipPanel = page.locator('[data-msg="cm_skip_disc"] [data-skip-panel="disclosure_nothing_left"]')
      await skipPanel.waitFor()
      assert.match(await skipPanel.locator("[data-skip-audience]").innerText(), /测试群/)
      await skipPanel.locator("[data-skip-member-hint]").waitFor()
      assert.match(await skipPanel.locator("[data-skip-spans]").innerText(), /内部配置细节/)
      assert.match(await skipPanel.locator("[data-skip-draft]").innerText(), /这是仅在 Steve 可见的原草稿/)
      await fits()
      const beforeDraftQueries = recordQueries.length
      await skipPanel.locator('[data-skip-action="draft_for_approval"]').click()
      for (let i = 0; i < 40 && (!promoted.length || recordQueries.length === beforeDraftQueries); i++) await page.waitForTimeout(25)
      assert.deepEqual(promoted, ["cm_skip_disc"])
      assert.ok(recordQueries.length > beforeDraftQueries, "draft_for_approval must trigger its post-promote reload")
      await skipPanel.locator('[data-skip-action="draft_for_approval"]').waitFor({ state: "detached" })
      // what Steve did, only where it changes something: the failed trigger word says why and leads to your conversation,
      // a handoff links its item, a card waits; recording a message and an answer given in the chat say nothing
      const ai = page.locator('[data-msg="cm_ai"] [data-handling="failed"]')
      assert.match(await ai.innerText(), /失败/)
      assert.match(await ai.innerText(), /模型服务暂时不可用/)
      assert.match(await ai.locator('[data-handling-main="tm_ai"]').innerText(), /到 Steve 里看/)
      assert.equal(await page.locator('[data-msg="cm_lunch"] [data-handling]').count(), 0, "only recorded: nothing said")
      assert.equal(await page.locator('[data-msg="cm_in1"] [data-handling]').count(), 0, "answered: the answer is the next message")
      await page.locator('[data-msg="cm_wait"] [data-handling-decision="dec_1"]').waitFor()
      // #8: failed outbound message keeps its action button and does not duplicate "没有发出去"
      const failText = await page.locator('[data-msg="cm_late"] [data-chan-out="failed"]').innerText()
      assert.match(failText, /没有发出去.*飞书暂时不可用/s)
      assert.equal(failText.split("没有发出去").length - 1, 1, `should not repeat 没有发出去: ${failText}`)
      await page.locator('[data-msg="cm_late"] [data-chan-out-decision="dec_2"] [data-chan-out-review]').waitFor()
      // read up to the newest message shown
      for (let i = 0; i < 50 && !reads.length; i++) await page.waitForTimeout(20)
      assert.deepEqual(reads, [page1.at(-1).created])
      await page.evaluate(() => {
        window.dispatchEvent(new CustomEvent("fixture-space-live", {
          detail: {
            space: "chan:sp_ops",
            event: { type: "steve.thinking", on: true, ws: "default", space: "chan:sp_ops", mid: "cm_late", phase: "route", started_at: Date.now() - 2000, at: Date.now() },
          },
        }))
      })
      const imLive = page.locator('[data-im-live-steps="chan:sp_ops"] [data-live-steps="route"]')
      await imLive.waitFor()
      assert.match(await imLive.innerText(), /正在理解/)
      await page.locator('[data-im-live-steps="chan:sp_ops"] [data-im-live-stop]').waitFor()
      await fits(); if (shots) { await settle(page); await shot("live-route") }
      await page.evaluate(() => {
        window.dispatchEvent(new CustomEvent("fixture-space-live", {
          detail: {
            space: "chan:sp_ops",
            event: { type: "steve.thinking", on: false, ws: "default", space: "chan:sp_ops", mid: "cm_late", at: Date.now() },
          },
        }))
      })
      await imLive.waitFor({ state: "detached" })
      await fits(); await shot("record")
      // earlier messages, a page at a time: scroll-to-top auto-loads local page, then manual click loads remote >7d page to history end
      await page.locator("[data-record-older] button").waitFor()
      await page.evaluate(() => { const s = document.querySelector("[data-chat-scroll]"); if (s) s.scrollTop = 0 })
      await page.locator('[data-msg="cm_old"]').waitFor()
      assert.equal(await page.locator('[data-msg="cm_old"] [data-handling]').count(), 0, "a skip says nothing")
      await page.locator('[data-record-older="more"] button').waitFor()
      assert.equal(await page.locator('[data-msg="cm_remote_old"]').count(), 0, "programmatic scrollTop restore after local prepend must not cascade into remote fetch")
      await page.locator('[data-record-older="more"] button').evaluate((el) => el.click())
      await page.locator('[data-msg="cm_remote_old"]').waitFor()
      await page.locator("[data-record-history-end]").waitFor()
      assert.equal(await page.locator("[data-record-older]").count(), 0)
      assert.ok(recordQueries.some((q) => q.includes("before_id=cm_lunch") && !q.includes("include_remote")), `expected local before page query: ${JSON.stringify(recordQueries)}`)
      assert.ok(recordQueries.some((q) => q.includes("include_remote=true") && q.includes(`remote_before=${page0[0].created}`)), `expected remote cursor query: ${JSON.stringify(recordQueries)}`)
      // Mid-run cm_out1 stays tightly grouped with cm_out_persona (<= 8px) and reveals inline [data-im-hover-meta] without narrowing prose or overlapping cm_out_persona
      await page.locator('[data-msg="cm_out1"]').hover()
      await page.waitForFunction(() => getComputedStyle(document.querySelector('[data-msg="cm_out1"] [data-im-hover-meta]')).opacity === "1")
      const imHoverGeo = await page.evaluate(() => {
        const tl = document.querySelector("[data-im-timeline]")
        const tlRight = tl.getBoundingClientRect().right - parseFloat(getComputedStyle(tl).paddingRight)
        const rRect = document.querySelector('[data-msg="cm_out1"]').getBoundingClientRect()
        const bRect = document.querySelector('[data-msg="cm_out1"] [data-im-bubble]').getBoundingClientRect()
        const hRect = document.querySelector('[data-msg="cm_out1"] [data-im-hover-meta]').getBoundingClientRect()
        const nextRect = document.querySelector('[data-msg="cm_out_persona"]').getBoundingClientRect()
        return { bubbleRight: bRect.right, tlRight, runGap: nextRect.top - rRect.bottom, hoverBottom: hRect.bottom, nextTop: nextRect.top }
      })
      assert.ok(Math.abs(imHoverGeo.bubbleRight - imHoverGeo.tlRight) <= 2, `IM hover reveal must not narrow body text: ${JSON.stringify(imHoverGeo)}`)
      assert.ok(imHoverGeo.runGap >= 0 && imHoverGeo.runGap <= 8, `Consecutive Steve rows must keep tight intra-run spacing: ${JSON.stringify(imHoverGeo)}`)
      assert.ok(imHoverGeo.hoverBottom <= imHoverGeo.nextTop + 1, `IM hover strip must clear next row: ${JSON.stringify(imHoverGeo)}`)
      // Run-end cm_out_persona reveals [data-im-hover-meta] cleanly below its bubble and clears cm_q1
      await page.locator('[data-msg="cm_out_persona"]').hover()
      await page.waitForFunction(() => getComputedStyle(document.querySelector('[data-msg="cm_out_persona"] [data-im-hover-meta]')).opacity === "1")
      const runEndGeo = await page.evaluate(() => {
        const tl = document.querySelector("[data-im-timeline]")
        const tlRight = tl.getBoundingClientRect().right - parseFloat(getComputedStyle(tl).paddingRight)
        const bRect = document.querySelector('[data-msg="cm_out_persona"] [data-im-bubble]').getBoundingClientRect()
        const hRect = document.querySelector('[data-msg="cm_out_persona"] [data-im-hover-meta]').getBoundingClientRect()
        const nextRect = document.querySelector('[data-msg="cm_q1"]').getBoundingClientRect()
        return { bubbleRight: bRect.right, tlRight, hoverTop: hRect.top, bubbleBottom: bRect.bottom, hoverBottom: hRect.bottom, nextTop: nextRect.top }
      })
      assert.ok(Math.abs(runEndGeo.bubbleRight - runEndGeo.tlRight) <= 2, `Run-end IM hover reveal must not narrow body text: ${JSON.stringify(runEndGeo)}`)
      assert.ok(runEndGeo.hoverTop >= runEndGeo.bubbleBottom - 1, `Run-end hover strip belongs below bubble: ${JSON.stringify(runEndGeo)}`)
      assert.ok(runEndGeo.hoverBottom <= runEndGeo.nextTop + 1, `Run-end hover strip must clear next speaker row: ${JSON.stringify(runEndGeo)}`)
      await page.mouse.move(0, 0)
      await page.locator('[data-msg="cm_item"] [data-handling-item="ST-12"]').click()
      await page.waitForFunction(() => location.hash === "#/items/ST-12")
      // the platform tab leads to its account's chats, every time; the identity switch to the other account's
      await page.evaluate(() => { location.hash = "#/c/chan:sp_ops" })
      await tabs.locator('[data-channel="con_bot"]').click()
      await page.waitForFunction(() => location.hash === "#/im/con_bot")
      await page.locator('[data-conversation-row="chan:sp_rel"] [data-conversation-unread]').waitFor()
      assert.equal(lists.at(-1), "con_bot")
      assert.equal(await page.locator('[data-conversation-row="chan:sp_rel"] [data-conversation-unread]').innerText(), "99+")
      await page.locator('[data-conversation-row="chan:sp_ops"] [data-conversation-last]').waitFor()
      // real sender attribution in conversation list: alert bot & Steve persona keep their own names (never "我")
      assert.equal(await page.locator('[data-conversation-row="chan:sp_ops"] [data-conversation-author="other"]').innerText(), "告警机器人：[P1] CPU > 95%")
      assert.equal(await page.locator('[data-conversation-row="chan:sp_rel"] [data-conversation-author="steve"]').innerText(), "值班小运：巡检正常")
      await page.evaluate(() => { location.hash = "#/" })
      await tabs.locator('[data-channel="con_bot"]').click()
      await page.waitForFunction(() => location.hash === "#/im/con_bot", undefined, { timeout: 3000 })
      await page.locator("[data-channel-identity]").click()
      // identity dropdown shows each identity's own unread count
      assert.equal(await page.locator('[data-channel-identity-option="con_me"] [data-channel-identity-unread="1"]').innerText(), "1")
      await page.locator('[data-channel-identity-option="con_me"]').click()
      await page.waitForFunction(() => location.hash === "#/im/con_me")
      await page.locator('[data-conversation-row="chan:sp_dm"]').waitFor()
      assert.equal(lists.at(-1), "con_me")
      assert.equal(await page.locator('[data-conversation-row="chan:sp_dm"] [data-conversation-author="other"]').innerText(), "明天见")
      assert.equal(await page.locator('[data-conversation-row="chan:sp_ops"] [data-conversation-author="me"]').innerText(), "我：我来看下")
      assert.equal(await page.locator('[data-conversation-row="chan:sp_proxy"] [data-conversation-author="steve"]').innerText(), "Steve：已代发确认")
      assert.match(await page.locator('[data-channel-tabs] [aria-current="page"]').innerText(), /飞书 · 我的飞书/)
      // #11: opening a shared group (whose primary connection is con_bot) from con_me's list keeps con_me active
      const listLenBeforeOpen = lists.length
      await page.locator('[data-conversation-row="chan:sp_ops"] button').first().click()
      await page.waitForFunction(() => location.hash === "#/c/chan:sp_ops")
      await page.locator('[data-msg="cm_short"]').waitFor()
      assert.match(await page.locator('[data-channel-tabs] [aria-current="page"]').innerText(), /飞书 · 我的飞书/)
      assert.equal(lists.length, listLenBeforeOpen, "opening shared group keeps con_me list without re-querying con_bot")
      assert.equal(await page.evaluate(() => JSON.parse(localStorage.getItem("steve.im.identity") ?? "{}")["飞书"]), "con_me")
      if (width < 1024) {
        await page.locator("[data-im-back]").click()
        await page.waitForFunction(() => location.hash === "#/im/con_me")
        await page.locator('[data-conversation-row="chan:sp_dm"]').waitFor()
      }
      // #12: All channels tab lists disconnected spaces too and stays active when opening one
      await tabs.locator('[data-channel="all"]').click()
      await page.waitForFunction(() => location.hash === "#/im")
      await page.locator('[data-conversation-row="chan:sp_off"]').waitFor()
      assert.equal(lists.at(-1), "")
      assert.equal(await page.locator('[data-conversation-row="chan:sp_off"] [data-conversation-author="other"]').innerText(), "断开前留存的消息")
      await page.locator('[data-conversation-row="chan:sp_off"] button').first().click()
      await page.waitForFunction(() => location.hash === "#/c/chan:sp_off")
      await page.locator('[data-msg="cm_off1"]').waitFor()
      const offSys = page.locator('[data-msg="cm_off_sys"][data-im-system-notice]')
      await offSys.waitFor()
      assert.equal(await page.locator('[data-msg="cm_off_sys"] [data-im-sender]').count(), 0)
      assert.match(await offSys.innerText(), /系统消息/)
      assert.doesNotMatch(await offSys.innerText(), /Feishu system message/)
      assert.match(await page.locator('[data-msg="cm_off1"] [data-im-sender]').innerText(), /李雷/)
      assert.equal(await tabs.locator('[data-channel="all"]').getAttribute("aria-current"), "page")
      // #6: expanding a folded long message at the bottom keeps the bubble top in view instead of scrolling to the end
      await page.evaluate(() => { location.hash = "#/c/chan:sp_long" })
      await page.locator('[data-msg="cm_long_big"] [data-im-fold]').waitFor()
      const beforeExpand = await page.evaluate(() => {
        const s = document.querySelector("[data-chat-scroll]").getBoundingClientRect()
        const b = document.querySelector('[data-msg="cm_long_big"] [data-im-bubble]').getBoundingClientRect()
        return { scrollerTop: s.top, bubbleTop: b.top }
      })
      assert.ok(beforeExpand.bubbleTop >= beforeExpand.scrollerTop - 4)
      await page.locator('[data-msg="cm_long_big"] [data-im-fold]').click()
      await page.waitForTimeout(150)
      const afterExpand = await page.evaluate(() => {
        const s = document.querySelector("[data-chat-scroll]").getBoundingClientRect()
        const b = document.querySelector('[data-msg="cm_long_big"] [data-im-bubble]').getBoundingClientRect()
        return { scrollerTop: s.top, bubbleTop: b.top }
      })
      assert.ok(afterExpand.bubbleTop >= afterExpand.scrollerTop - 4, `expanding long fold yanked top out of view: ${afterExpand.bubbleTop} < ${afterExpand.scrollerTop}`)
      await fits(); await shot("list")
      // #OP-R1: setting scrollTop = 0 right before a DOM/layout mutation must not let syncBottom snap back to bottom before scroll fires
      await page.evaluate(() => { location.hash = "#/c/chan:sp_pin_race" })
      await page.locator('[data-msg="cm_pr_15"]').waitFor()
      await page.waitForFunction(() => {
        const s = document.querySelector("[data-chat-scroll]")
        return !!s && s.scrollHeight > s.clientHeight + 200 && s.scrollTop > 100
      })
      const pinRace = await page.evaluate(() => {
        const s = document.querySelector("[data-chat-scroll]")
        const timeline = document.querySelector("[data-im-timeline]")
        if (!s || !timeline) return null
        const before = s.scrollTop
        const maxBottom = s.scrollHeight - s.clientHeight
        s.scrollTop = 0
        const probe = document.createElement("div")
        probe.style.height = "80px"
        probe.textContent = "race probe"
        timeline.appendChild(probe)
        return { before, maxBottom }
      })
      assert.ok(pinRace && pinRace.before > 100)
      await page.locator('[data-msg="cm_pr_old"]').waitFor()
      const pinRaceAfterTop = await page.evaluate(() => document.querySelector("[data-chat-scroll]")?.scrollTop ?? -1)
      assert.ok(pinRaceAfterTop < pinRace.maxBottom - 80, `OP-R1: MutationObserver snapped scrollTop back to bottom: after=${pinRaceAfterTop}, before=${pinRace.before}`)
      // #OP-R2: an in-flight older() response resolving after jumpToLatest() must be discarded cleanly (no silent gap, no fake history_end)
      await page.evaluate(() => { location.hash = "#/c/chan:sp_jump_race" })
      await page.locator('[data-msg="cm_jr_2"]').waitFor()
      await page.locator('[data-record-older="more"] button').waitFor()
      await page.locator("[data-jump-latest]").waitFor()
      await page.locator('[data-record-older="more"] button').evaluate((el) => el.click())
      for (let i = 0; i < 40 && !staleOlderRequested; i++) await page.waitForTimeout(25)
      assert.equal(staleOlderRequested, true, "stale older() request must be in flight")
      await page.locator("[data-jump-latest]").click()
      await page.locator('[data-msg="cm_jr_501"]').waitFor()
      await page.locator('[data-msg="cm_jr_502"]').waitFor()
      await page.locator('[data-record-older="more"] button').waitFor()
      releaseStaleOlder()
      await staleOlderFulfilled
      await page.evaluate(() => new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r))))
      const idsAfterJump = await page.locator("[data-im-timeline] [data-msg]").evaluateAll((xs) => xs.map((x) => x.getAttribute("data-msg")))
      assert.deepEqual(idsAfterJump, ["cm_jr_501", "cm_jr_502"], "OP-R2: stale older() must not prepend onto reset latest window")
      assert.equal(await page.locator("[data-record-history-end]").count(), 0, "OP-R2: stale history_end must not overwrite reset window")
      assert.equal(await page.locator('[data-record-older="more"] button').count(), 1)
      await page.locator('[data-record-older="more"] button').evaluate((el) => el.click())
      await page.locator('[data-msg="cm_jr_500"]').waitFor()
      await page.locator("[data-record-history-end]").waitFor()
      assert.equal(postResetOlderQueries, 1)
      assert.deepEqual(errors, [])
      checks++
    } catch (e) { if (shots) await page.screenshot({ path: `${shots}/channel-record-failure-${width}.png`, fullPage: true }); console.error(errors); throw e } finally { await page.close() }
  }
  // Overflow channels on narrow desktop: inline horizontal scroll with edge fade without squeezing right controls
  {
    const overflowChannels = [
      ...channels,
      { connection: "con_slack", name: "Engineering Operations", provider: "Slack", mode: "bot", status: "ok", conversations: 4, unread: 14 },
      { connection: "con_discord", name: "OnCall Escalations", provider: "Discord", mode: "bot", status: "ok", conversations: 2, unread: 5 },
      { connection: "con_teams", name: "Release Pipelines", provider: "Teams", mode: "bot", status: "ok", conversations: 1, unread: 1 },
      { connection: "con_matrix", name: "Infrastructure Matrix", provider: "Matrix", mode: "bot", status: "ok", conversations: 1, unread: 3 },
      { connection: "con_telegram", name: "Support Triage", provider: "Telegram", mode: "bot", status: "ok", conversations: 2, unread: 7 },
    ]
    const page = await browser.newPage({ viewport: { width: 1280, height: 800 }, locale: "zh-CN", reducedMotion: "reduce" })
    page.setDefaultTimeout(12000)
    const errors = []
    page.on("pageerror", (e) => errors.push(e.message))
    await page.route("**/*", async (route) => {
      const req = route.request(), u = new URL(req.url())
      if (u.origin !== base) return route.abort()
      if (!u.pathname.startsWith("/api/")) return route.continue()
      const p = decodeURIComponent(u.pathname)
      if (p === "/api/conversations/channels") return route.fulfill({ json: { channels: overflowChannels } })
      if (p === "/api/conversations/chan:sp_ops/messages") return route.fulfill({ json: { conversation: badge, messages } })
      if (p === "/api/conversations/chan:sp_ops/record") return route.fulfill({ json: { records: page1, has_more: false, next: null } })
      if (p === "/api/conversations") return route.fulfill({ json: { conversations: [row("sp_ops", "运维群", { unread: 2 })], total: 1, has_more: false, next_offset: null } })
      return route.fulfill({ status: 404, json: {} })
    })
    try {
      await page.goto(base + "/test/fixtures/chat-layout.html?conv=chan:sp_ops")
      const tabs = page.locator("[data-channel-tabs]")
      await tabs.waitFor()
      await page.waitForFunction(() => (document.querySelector("[data-channel-tabs]")?.getAttribute("data-more") ?? "").includes("end"))
      const geo = await page.evaluate(() => {
        const header = document.querySelector("[data-chat-header]")
        const tabsEl = document.querySelector("[data-channel-tabs]")
        const railEl = document.querySelector("[data-rail-toggle]")
        const hr = header.getBoundingClientRect()
        const rr = railEl.getBoundingClientRect()
        return {
          headerH: hr.height,
          scrollW: tabsEl.scrollWidth,
          clientW: tabsEl.clientWidth,
          more: tabsEl.getAttribute("data-more") ?? "",
          tabsRight: tabsEl.getBoundingClientRect().right,
          railLeft: rr.left,
          railW: rr.width,
          railScrollW: railEl.scrollWidth,
          railClientW: railEl.clientWidth,
          railRight: rr.right,
          headerRight: hr.right,
          docOverflow: document.documentElement.scrollWidth > window.innerWidth,
        }
      })
      assert.ok(geo.headerH <= 54, `overflow header must stay single row, got ${geo.headerH}`)
      assert.ok(geo.scrollW > geo.clientW + 20, `overflow tabs must scroll horizontally: ${JSON.stringify(geo)}`)
      assert.ok(geo.more.includes("end"), `overflow tabs must mark data-more=end: ${JSON.stringify(geo)}`)
      assert.ok(geo.railW > 0 && geo.railScrollW <= geo.railClientW + 1, `overflow must not clip right rail toggle: ${JSON.stringify(geo)}`)
      assert.ok(geo.tabsRight <= geo.railLeft + 1 && geo.railRight <= geo.headerRight + 1, `overflow tabs must not squeeze or collide with rail toggle: ${JSON.stringify(geo)}`)
      assert.equal(geo.docOverflow, false, "overflow header must not cause document horizontal scroll")
      assert.deepEqual(errors, [])
      checks++
    } finally {
      await page.close()
    }
  }
  console.log(JSON.stringify({ passed: true, widths: [1280, 390, "1280-overflow"], checks, source: "fixture-only; no real Hub" }))
} finally { await browser.close() }
