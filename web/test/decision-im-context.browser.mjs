/* Decision card full original message (expandable when long) + primary "View conversation in Steve"
 * link + secondary source-app link + IM page anchored context jump & highlight (#917).
 * Mocked API, synthetic data only; no Hub or external messaging service is contacted. */
import assert from "node:assert/strict"
import { mkdirSync } from "node:fs"
import { settle } from "./settle.mjs"

const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright")
const browser = await chromium.launch({
  headless: true,
  ...(process.env.PLAYWRIGHT_EXECUTABLE ? { executablePath: process.env.PLAYWRIGHT_EXECUTABLE } : {}),
})
const base = process.env.STEVE_TEST_WEB || "http://127.0.0.1:5193"
const shots = process.env.STEVE_TEST_SHOTS
if (shots) mkdirSync(shots, { recursive: true })

const LONG_ORIGINAL = [
  "周四下午三点的方案评审前，有几件事麻烦你先拍板：",
  "1. 灰度放量窗口是否保留在周五上午十点？如果推迟到下周一，值班排期和监控演练都需要同步顺延。",
  "2. 核心接口超时告警阈值建议从 2% 收紧到 1%，这样在灰度阶段就能尽早发现尾部延迟抖动，避免影响主链路。",
  "3. 客户侧变更通知草稿我已整理好，主要说明切换期间无停机、预计观察两小时；请确认是否按这个口径统一回复群里。",
  "4. 另外，测试环境的压测报告在附件里，峰值 QPS 是线上日常的三倍，CPU 和连接池水位都在安全范围内。",
  "5. 如果周四下午你有冲突，也可以改到周五上午九点半前快速过一遍，我先把会议室预留着。",
].join("\n\n")

const FEISHU_URL = "https://applink.feishu.cn/client/chat/open?openChatId=oc_synth_ops"
const now = Date.now()
const min = 60_000

const badge = {
  space: "chan:sp_ops",
  space_id: "sp_ops",
  name: "版本发布讨论群",
  provider: "飞书",
  dm: false,
  kind: "group",
  system: "feishu",
  member_count: 8,
  mode: "self",
  has_external: false,
  connection: "con_me",
  open_url: FEISHU_URL,
  open_provider: "feishu",
}

const channels = [
  { connection: "con_me", name: "我的飞书", provider: "飞书", mode: "self", status: "ok", conversations: 4, unread: 1 },
]

const convRow = {
  ...badge,
  count: 24,
  last: now - min,
  last_text: "周五上午十点窗口已锁定，大家按清单推进。",
  last_author: "me",
  closed: false,
  unread: 1,
}

const rec = (id, minsAgo, direction, sender, text, more = {}) => ({
  id,
  space_id: "sp_ops",
  direction,
  sender: { name: sender, party_id: null, avatar: {} },
  persona_id: null,
  on_behalf: direction === "out" ? "owner" : "none",
  text,
  attachments: [],
  mentions: [],
  status: direction === "in" ? "received" : "sent",
  thread_key: null,
  reply_to: null,
  event_id: null,
  work_item_id: null,
  decision_id: null,
  created: now - minsAgo * min,
  sent: direction === "out" ? now - minsAgo * min : null,
  purged: null,
  basis: null,
  history: null,
  open_url: FEISHU_URL,
  open_provider: "feishu",
  reactions: [],
  turn: null,
  ...more,
})

const aroundWindow = [
  rec("cm_b1", 120, "in", "王然", "先把本周发布范围同步一下，共包含 3 个特性和 2 个稳定性修复。"),
  rec("cm_b2", 115, "in", "陈宁", "灰度白名单已经准备好了，内部账号和试点项目都会先覆盖。"),
  rec("cm_b3", 110, "in", "王然", "监控面板也补了核心延迟分位曲线，值班时可以直接看。"),
  rec("cm_b4", 105, "in", "陈宁", "压测刚跑完，连接池峰值占用 54%，没有异常抖动。"),
  rec("cm_b5", 100, "in", "李雷", "我整理了一份评审确认清单，马上发群里对齐一下。"),
  rec("cm_target", 95, "in", "李雷", LONG_ORIGINAL, {
    handling: { state: "waiting", label: "", reason: "", error: null, item: null, decision: "dec_h" },
  }),
  rec("cm_a1", 90, "in", "陈宁", "赞同把告警阈值收紧到 1%，灰度期更稳妥。"),
  rec("cm_a2", 86, "in", "王然", "回滚脚本我这边也演练过了，3 分钟内可以切回上一版。"),
  rec("cm_a3", 82, "in", "赵敏", "客户通知草稿我看过一遍，措辞清晰，等拍板就能发。"),
  rec("cm_a4", 78, "in", "陈宁", "那我们先按周四下午三点评审准备材料。"),
  rec("cm_a5", 72, "in", "李雷", "好的，有问题我随时在群里同步。"),
]

const afterWindow = [
  rec("cm_a6", 40, "in", "王然", "更新消息：监控演练已全部通过。"),
  rec("cm_a7", 35, "in", "陈宁", "更新消息：已同步值班表到发布看板。"),
]

const latestWindow = Array.from({ length: 28 }, (_, i) =>
  rec(
    `cm_latest_${String(i + 1).padStart(2, "0")}`,
    30 - i,
    "in",
    i % 2 === 0 ? "王然" : "陈宁",
    i === 27
      ? "周五上午十点窗口已锁定，大家按清单推进。"
      : `最新同步第 ${i + 1} 条：发布窗口检查、监控巡检与值班交接进度确认。`,
  ),
)

const olderWindow = [
  rec("cm_older_01", 200, "in", "王然", "更早历史第 1 条：上一轮发布复盘记录。"),
  rec("cm_older_02", 195, "in", "陈宁", "更早历史第 2 条：基线指标确认。"),
]

const purgedInlineWindow = [
  ...latestWindow.slice(0, 6),
  rec("cm_purged_inline", 18, "in", "李雷", null, { purged: now - 10 * min }),
  ...latestWindow.slice(6),
]

const draftNoSubWindow = [
  ...latestWindow,
  rec("cm_draft_nosub", 1, "out", "你本人", "草稿内容：周四下午三点可以评审。", {
    status: "draft",
    sent: null,
    decision_id: "dc_draft_nosub",
    out: { status: "draft", decision: "dc_draft_nosub", error: null },
  }),
]

const assertNoOverflow = async (page, label) => {
  const fit = await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)
  assert.ok(fit, `no horizontal overflow (${label})`)
}

const matrix = shots
  ? [[1280, "light"], [1280, "dark"], [390, "light"], [390, "dark"]]
  : [[1280, "light"], [390, "dark"]]

try {
  for (const [width, theme] of matrix) {
    const page = await browser.newPage({
      locale: "zh-CN",
      viewport: { width, height: 900 },
      reducedMotion: "reduce",
    })
    page.setDefaultTimeout(15_000)
    const errors = []
    const recordQueries = []
    let holdTargetAround = null
    let releaseTargetAround = null
    let targetAroundStartedResolve = null
    let targetAroundStarted = null
    page.on("pageerror", (e) => errors.push(e.message))

    await page.route("**/*", async (route) => {
      const req = route.request()
      const u = new URL(req.url())
      if (u.origin !== new URL(base).origin) return route.abort()
      if (!u.pathname.startsWith("/api/")) return route.continue()
      const p = decodeURIComponent(u.pathname)

      if (p === "/api/chan-messages/cm_in/context") {
        return route.fulfill({
          json: {
            direction: "in",
            space: { id: "sp_ops", name: "版本发布讨论群", kind: "group", external: false, member_count: 8 },
            recipient: { space_id: "sp_ops", space_name: "版本发布讨论群", kind: "group", member_count: 8, has_external: false, reply_to_sender: "李雷" },
            speaker: { as_you: true, mode: "self", name: "你本人" },
            as_you: true,
            persona: null,
            text: null,
            ai_mark: true,
            open_url: FEISHU_URL,
            open_provider: "feishu",
            reply_to: { id: "cm_in", sender: "李雷", text: LONG_ORIGINAL, at: now - 95 * min },
            before: [
              { id: "cm_b4", sender: "陈宁", text: "压测刚跑完，连接池峰值占用 54%，没有异常抖动。", at: now - 105 * min },
              { id: "cm_b5", sender: "李雷", text: "我整理了一份评审确认清单，马上发群里对齐一下。", at: now - 100 * min },
            ],
          },
        })
      }
      if (p === "/api/chan-messages/cm_out/context") {
        return route.fulfill({
          json: {
            direction: "out",
            space: { id: "sp_ops", name: "版本发布讨论群", kind: "group", external: false, member_count: 8 },
            recipient: { space_id: "sp_ops", space_name: "版本发布讨论群", kind: "group", member_count: 8, has_external: false, reply_to_sender: "李雷" },
            speaker: { as_you: true, mode: "self", name: "你本人" },
            as_you: true,
            persona: null,
            text: "周四下午三点可以评审，告警阈值收紧到 1% 和周五上午十点灰度窗口我都同意，通知草稿按当前口径推进。",
            ai_mark: true,
            why: "对方询问周四评审安排、告警阈值和灰度窗口，需要你拍板确认",
            disclosure: { verdict: "pass" },
            open_url: FEISHU_URL,
            open_provider: "feishu",
            reply_to: { id: "cm_in", sender: "李雷", text: LONG_ORIGINAL, at: now - 95 * min },
            before: [
              { id: "cm_b5", sender: "李雷", text: "我整理了一份评审确认清单，马上发群里对齐一下。", at: now - 100 * min },
            ],
          },
        })
      }
      if (p === "/api/conversations/channels") return route.fulfill({ json: { channels } })
      if (p === "/api/conversations") {
        return route.fulfill({ json: { conversations: [convRow], total: 1, has_more: false, next_offset: null } })
      }
      if (p === "/api/conversations/chan:sp_ops/messages") {
        return route.fulfill({ json: { conversation: badge, messages: [] } })
      }
      if (p === "/api/conversations/chan:sp_ops/record") {
        const around = u.searchParams.get("around")
        const afterId = u.searchParams.get("after_id")
        recordQueries.push({ around, afterId })
        if (around === "cm_target") {
          if (holdTargetAround) {
            targetAroundStartedResolve?.()
            await holdTargetAround
          }
          return route.fulfill({
            json: {
              records: aroundWindow,
              has_more: true,
              next: { before: aroundWindow[0].created, before_id: aroundWindow[0].id },
              has_newer: true,
              newer: { after: aroundWindow.at(-1).created, after_id: aroundWindow.at(-1).id },
              around_found: true,
            },
          })
        }
        if (around === "cm_draft_nosub") {
          return route.fulfill({
            json: {
              records: draftNoSubWindow,
              has_more: true,
              next: { before: draftNoSubWindow[0].created, before_id: draftNoSubWindow[0].id },
              has_newer: false,
              newer: null,
              around_found: true,
            },
          })
        }
        if (around === "cm_missing") {
          return route.fulfill({
            json: {
              records: latestWindow,
              has_more: true,
              next: { before: latestWindow[0].created, before_id: latestWindow[0].id },
              has_newer: false,
              newer: null,
              around_found: false,
              around_reason: "missing",
            },
          })
        }
        if (around === "cm_purged") {
          return route.fulfill({
            json: {
              records: latestWindow,
              has_more: true,
              next: { before: latestWindow[0].created, before_id: latestWindow[0].id },
              has_newer: false,
              newer: null,
              around_found: false,
              around_reason: "purged",
            },
          })
        }
        if (around === "cm_purged_inline") {
          return route.fulfill({
            json: {
              records: purgedInlineWindow,
              has_more: true,
              next: { before: purgedInlineWindow[0].created, before_id: purgedInlineWindow[0].id },
              has_newer: false,
              newer: null,
              around_found: true,
            },
          })
        }
        if (u.searchParams.get("before_id") === latestWindow[0].id) {
          return route.fulfill({
            json: {
              records: olderWindow,
              has_more: false,
              next: null,
              has_newer: false,
              newer: null,
            },
          })
        }
        if (afterId === "cm_a5") {
          return route.fulfill({
            json: {
              records: afterWindow,
              has_more: false,
              next: null,
              has_newer: false,
              newer: null,
            },
          })
        }
        return route.fulfill({
          json: {
            records: latestWindow,
            has_more: true,
            next: { before: latestWindow[0].created, before_id: latestWindow[0].id },
            has_newer: false,
            newer: null,
          },
        })
      }
      if (p.endsWith("/read") && req.method() === "POST") return route.fulfill({ json: { ok: true } })
      return route.fulfill({ status: 404, json: { error: "fixture" } })
    })

    const applyTheme = () => page.evaluate((t) => document.documentElement.classList.toggle("dark", t === "dark"), theme)

    // 1. Handoff ask card: full original message (collapsible), primary Steve link, secondary Feishu link.
    await page.goto(`${base}/test/fixtures/handoff-card.html`)
    await applyTheme()
    await page.locator("[data-open-in-steve]").waitFor()
    await page.waitForFunction(() => document.querySelector("[data-card-source] [data-reply-text]")?.textContent?.includes("测试环境的压测报告"))
    await settle(page)

    const source = page.locator("[data-card-source]")
    assert.equal(await source.locator("[data-reply-text]").textContent(), LONG_ORIGINAL, "full untruncated original text")
    assert.ok((await source.innerText()).includes("原消息") && !(await source.innerText()).includes("原消息摘录"))

    const toggle = source.locator("[data-original-toggle]")
    await toggle.waitFor()
    assert.equal(await toggle.getAttribute("aria-expanded"), "false")
    assert.ok((await toggle.innerText()).includes("展开完整原文"))
    const collapsedBox = await source.locator("[data-original-body]").boundingBox()
    assert.ok(collapsedBox && collapsedBox.height <= 140, `collapsed original height=${collapsedBox?.height}`)

    const steveLink = page.locator("a[data-open-in-steve]")
    const extLink = page.locator("a[data-open-in-app]")
    assert.equal(await steveLink.getAttribute("href"), "#/c/chan%3Asp_ops?m=cm_in")
    assert.ok((await steveLink.innerText()).includes("在 Steve 中查看会话"))
    assert.ok((await extLink.innerText()).includes("在飞书中打开"))
    assert.equal(await extLink.getAttribute("href"), FEISHU_URL)

    // Primary Steve link appears before secondary source-app link.
    const linkOrder = await page.locator("[data-channel-links] a").evaluateAll((xs) =>
      xs.map((x) => (x.hasAttribute("data-open-in-steve") ? "steve" : "ext")),
    )
    assert.deepEqual(linkOrder, ["steve", "ext"])
    await assertNoOverflow(page, `handoff-collapsed-${width}-${theme}`)
    if (shots) await page.screenshot({ path: `${shots}/handoff-collapsed-${width}-${theme}.png`, fullPage: true, animations: "disabled" })

    // Expand full original message and verify height grows & collapses back cleanly.
    await toggle.click()
    assert.equal(await toggle.getAttribute("aria-expanded"), "true")
    assert.ok((await toggle.innerText()).includes("收起原文"))
    const expandedBox = await source.locator("[data-original-body]").boundingBox()
    assert.ok(expandedBox && expandedBox.height > collapsedBox.height + 60, `expanded height ${expandedBox?.height} > ${collapsedBox?.height}`)
    await assertNoOverflow(page, `handoff-expanded-${width}-${theme}`)
    if (shots) await page.screenshot({ path: `${shots}/handoff-expanded-${width}-${theme}.png`, fullPage: true, animations: "disabled" })

    await toggle.click()
    assert.equal(await toggle.getAttribute("aria-expanded"), "false")

    // Preceding full messages expand in details.
    await page.locator("[data-reply-history] summary").click()
    await page.locator("[data-reply-history] > div").waitFor({ state: "visible" })
    assert.ok((await page.locator("[data-reply-history]").innerText()).includes("连接池峰值占用 54%"))

    // 2. Outbound approval card: full collapsible original message + primary Steve link + secondary Feishu link.
    await page.goto(`${base}/test/fixtures/handoff-card.html?approve`)
    await applyTheme()
    await page.locator("[data-out-reply-to] [data-original-toggle]").waitFor()
    await settle(page)
    assert.equal(await page.locator("a[data-open-in-steve]").getAttribute("href"), "#/c/chan%3Asp_ops?m=cm_in")
    assert.equal(await page.locator("a[data-open-in-app]").getAttribute("href"), FEISHU_URL)
    const approvalClip = await page.evaluate(() => {
      const preview = document.querySelector(".ui-apc__preview")?.getBoundingClientRect()
      const link = document.querySelector("a[data-open-in-steve]")?.getBoundingClientRect()
      return preview && link ? { previewBottom: preview.bottom, linkBottom: link.bottom } : null
    })
    assert.ok(approvalClip && approvalClip.linkBottom <= approvalClip.previewBottom + 1, `approval link must not be clipped at ${width}: ${JSON.stringify(approvalClip)}`)
    await assertNoOverflow(page, `approval-${width}-${theme}`)
    if (shots) await page.screenshot({ path: `${shots}/approval-${width}-${theme}.png`, fullPage: true, animations: "disabled" })

    // 3. Failed send recovery card: also provides Steve conversation jump + secondary source-app link.
    await page.goto(`${base}/test/fixtures/handoff-card.html?blocked`)
    await applyTheme()
    await page.locator("[data-send-recovery] a[data-open-in-steve]").waitFor()
    assert.equal(await page.locator("[data-send-recovery] a[data-open-in-steve]").getAttribute("href"), "#/c/chan%3Asp_ops?m=cm_in")
    assert.equal(await page.locator("[data-send-recovery] a[data-open-in-app]").getAttribute("href"), FEISHU_URL)
    await assertNoOverflow(page, `recovery-${width}-${theme}`)

    // 4. IM page anchored jump: loads around context, scrolls to & highlights target message with before/after context.
    await page.goto(`${base}/test/fixtures/chat-layout.html#/c/chan%3Asp_ops?m=cm_target`)
    await applyTheme()
    const focusedRow = page.locator('[data-msg="cm_target"][data-im-focused="true"]')
    await focusedRow.waitFor()
    await focusedRow.locator("[data-im-focus-badge]").waitFor()
    await page.locator('[data-msg="cm_b5"]').waitFor()
    await page.locator('[data-msg="cm_a1"]').waitFor()
    await settle(page)
    await page.waitForTimeout(150)

    assert.ok(recordQueries.some((q) => q.around === "cm_target"), `expected around=cm_target query, saw ${JSON.stringify(recordQueries)}`)

    // Target message must be scrolled into view inside the IM scroller (not snapped away to the bottom).
    const visibility = await page.evaluate(() => {
      const scroller = document.querySelector("[data-chat-scroll]")
      const target = document.querySelector('[data-msg="cm_target"]')
      if (!scroller || !target) return null
      const s = scroller.getBoundingClientRect()
      const t = target.getBoundingClientRect()
      return {
        scrollerTop: s.top,
        scrollerBottom: s.bottom,
        targetTop: t.top,
        targetBottom: t.bottom,
        scrollTop: scroller.scrollTop,
        maxScroll: scroller.scrollHeight - scroller.clientHeight,
      }
    })
    assert.ok(visibility, "target and scroller present")
    assert.ok(
      visibility.targetTop < visibility.scrollerBottom - 20 && visibility.targetBottom > visibility.scrollerTop + 20,
      `target message should be visible inside scroll viewport at ${width}: ${JSON.stringify(visibility)}`,
    )
    await assertNoOverflow(page, `im-anchored-${width}-${theme}`)
    if (shots) await page.screenshot({ path: `${shots}/im-anchored-${width}-${theme}.png`, animations: "disabled" })

    // Load newer messages below the historical context window.
    await page.locator("[data-record-newer-more]").click()
    await page.locator('[data-msg="cm_a6"]').waitFor()
    await page.locator('[data-msg="cm_a7"]').waitFor()

    // Jump to latest from anchored slice clears `?m=` and loads latest records.
    await page.reload()
    await applyTheme()
    await page.locator("[data-jump-latest]").waitFor()
    await page.locator("[data-jump-latest]").click()
    await page.locator('[data-msg="cm_latest_28"]').waitFor()
    assert.equal(await page.evaluate(() => location.hash), "#/c/chan%3Asp_ops")

    // Missing anchor on a long overflowing conversation: pins to bottom while keeping fixed header banner visible in viewport.
    await page.goto(`${base}/test/fixtures/chat-layout.html#/c/chan%3Asp_ops?m=cm_missing`)
    await applyTheme()
    const missingBanner = page.locator('[data-im-focus-missing="missing"]')
    await missingBanner.waitFor()
    await page.locator('[data-msg="cm_latest_28"]').waitFor()
    await settle(page)
    assert.ok((await missingBanner.innerText()).includes("未找到目标消息"))
    const missingMetrics = await page.evaluate(() => {
      const b = document.querySelector('[data-im-focus-missing="missing"]')?.getBoundingClientRect()
      const s = document.querySelector("[data-chat-scroll]")
      const sr = s?.getBoundingClientRect()
      return b && s && sr
        ? { top: b.top, bottom: b.bottom, height: b.height, scrollerTop: sr.top, scrollTop: s.scrollTop, scrollHeight: s.scrollHeight, clientHeight: s.clientHeight, innerHeight }
        : null
    })
    assert.ok(missingMetrics, "missing banner and scroller present")
    assert.ok(missingMetrics.scrollHeight > missingMetrics.clientHeight + 200, `long chat must overflow vertically: ${JSON.stringify(missingMetrics)}`)
    assert.ok(missingMetrics.scrollTop > 100, `long chat must stay pinned near bottom: ${JSON.stringify(missingMetrics)}`)
    assert.ok(
      missingMetrics.top >= 0 && missingMetrics.bottom <= missingMetrics.innerHeight && missingMetrics.bottom <= missingMetrics.scrollerTop + 2,
      `missing fallback banner must stay pinned above scroller in viewport at ${width}: ${JSON.stringify(missingMetrics)}`,
    )
    await assertNoOverflow(page, `im-fallback-missing-${width}-${theme}`)
    if (shots) await page.screenshot({ path: `${shots}/im-fallback-missing-${width}-${theme}.png`, animations: "disabled" })

    // Retention-expired (purged) anchor: shows purged notice in fixed header, pins bottom, and keeps OlderRecords scroll anchoring working.
    await page.goto(`${base}/test/fixtures/chat-layout.html#/c/chan%3Asp_ops?m=cm_purged`)
    await applyTheme()
    const purgedBanner = page.locator('[data-im-focus-missing="purged"]')
    await purgedBanner.waitFor()
    await page.locator('[data-msg="cm_latest_28"]').waitFor()
    await settle(page)
    assert.ok((await purgedBanner.innerText()).includes("超过保留期限"))
    const purgedBox = await purgedBanner.boundingBox()
    assert.ok(purgedBox && purgedBox.y >= 0 && purgedBox.y + purgedBox.height <= 900, `purged banner visible in viewport: ${JSON.stringify(purgedBox)}`)
    await assertNoOverflow(page, `im-fallback-purged-${width}-${theme}`)
    if (shots) await page.screenshot({ path: `${shots}/im-fallback-purged-${width}-${theme}.png`, animations: "disabled" })

    // Defensive client fallback when a purged row arrives inside an `around_found: true` payload:
    // settles scrolledFocus, shows purged notice, pins to bottom, and does not break OlderRecords prepend anchoring.
    await page.goto(`${base}/test/fixtures/chat-layout.html#/c/chan%3Asp_ops?m=cm_purged_inline`)
    await applyTheme()
    await page.locator('[data-im-focus-missing="purged"]').waitFor()
    await page.locator('[data-msg="cm_latest_28"]').waitFor()
    await settle(page)
    const inlineBottom = await page.evaluate(() => {
      const s = document.querySelector("[data-chat-scroll]")
      return s ? { scrollTop: s.scrollTop, maxScroll: s.scrollHeight - s.clientHeight } : null
    })
    assert.ok(inlineBottom && inlineBottom.scrollTop > 100, `inline purged anchor must pin to bottom instead of freezing at 0: ${JSON.stringify(inlineBottom)}`)
    await page.evaluate(() => { const s = document.querySelector("[data-chat-scroll]"); if (s) s.scrollTop = 0 })
    await page.locator("[data-record-older] button").click()
    await page.locator('[data-msg="cm_older_01"]').waitFor()
    const afterPrependTop = await page.evaluate(() => document.querySelector("[data-chat-scroll]")?.scrollTop ?? 0)
    assert.ok(afterPrependTop > 0, `OlderRecords prepend must preserve scroll anchor after purged fallback (got scrollTop=${afterPrependTop})`)

    // Same-space transition from a missing anchor (`?m=cm_missing`) to a valid anchor (`?m=cm_target`):
    // while the new `around=cm_target` request is still in flight, the stale missing banner must not flash.
    await page.goto(`${base}/test/fixtures/chat-layout.html#/c/chan%3Asp_ops?m=cm_missing`)
    await applyTheme()
    await page.locator('[data-im-focus-missing="missing"]').waitFor()
    holdTargetAround = new Promise((resolve) => { releaseTargetAround = resolve })
    targetAroundStarted = new Promise((resolve) => { targetAroundStartedResolve = resolve })
    await page.evaluate(() => { location.hash = "#/c/chan%3Asp_ops?m=cm_target" })
    await targetAroundStarted
    assert.equal(
      await page.locator("[data-im-focus-missing]").count(),
      0,
      "previous anchor's fallback banner must clear immediately when switching `?m=` within the same space",
    )
    releaseTargetAround()
    holdTargetAround = null
    await page.locator('[data-msg="cm_target"][data-im-focused="true"]').waitFor()
    assert.equal(await page.locator("[data-im-focus-missing]").count(), 0)

    // Decision-only owned draft without `subject_id`: filtered out of `visibleRecords` by `out.decision`,
    // rendered once by `<ConversationDraft>`, shows no false missing banner, pins to bottom, and keeps OlderRecords working.
    await page.evaluate(() => {
      window.dispatchEvent(new CustomEvent("fixture-seed-decisions", {
        detail: [{
          type: "approve",
          subject: "chan_message",
          subjectId: "",
          q: "草稿待发送",
          draft: "草稿内容：周四下午三点可以评审。",
          since: "刚刚",
          decision: "dc_draft_nosub",
          session: null,
          options: ["yes", "no"],
          by: "steve",
          tier: "draft",
          space: "sp_ops",
        }],
      }))
      location.hash = "#/c/chan%3Asp_ops?m=cm_draft_nosub"
    })
    await page.locator('[data-conversation-draft="dc_draft_nosub"]').waitFor()
    await settle(page)
    assert.equal(await page.locator('[data-msg="cm_draft_nosub"]').count(), 0, "owned draft rendered once by ConversationDraft")
    assert.equal(await page.locator("[data-im-focus-missing]").count(), 0, "decision-only owned draft anchor must not show missing banner")
    await page.evaluate(() => { const s = document.querySelector("[data-chat-scroll]"); if (s) s.scrollTop = 0 })
    await page.locator("[data-record-older] button").click()
    await page.locator('[data-msg="cm_older_01"]').waitFor()
    const draftPrependTop = await page.evaluate(() => document.querySelector("[data-chat-scroll]")?.scrollTop ?? 0)
    assert.ok(draftPrependTop > 0, `OlderRecords prepend must stay anchored after decision-only draft focus (got scrollTop=${draftPrependTop})`)

    assert.deepEqual(errors, [], `zero page errors at ${width} ${theme}`)
    await page.close()
  }

  // 5. English locale verification.
  const enPage = await browser.newPage({ locale: "en", viewport: { width: 390, height: 900 }, reducedMotion: "reduce" })
  const enErrors = []
  enPage.on("pageerror", (e) => enErrors.push(e.message))
  await enPage.route("**/*", (route) => {
    const u = new URL(route.request().url())
    if (u.origin !== new URL(base).origin) return route.abort()
    if (u.pathname === "/api/chan-messages/cm_in/context") {
      return route.fulfill({
        json: {
          direction: "in",
          space: { id: "sp_ops", name: "Release Chat", kind: "group", external: false, member_count: 8 },
          as_you: true,
          persona: null,
          text: null,
          open_url: FEISHU_URL,
          open_provider: "feishu",
          reply_to: { id: "cm_in", sender: "Alex", text: Array.from({ length: 10 }, (_, i) => `Paragraph ${i + 1}: Please confirm the rollout checklist and alert thresholds before Thursday afternoon.`).join("\n\n"), at: now },
          before: [],
        },
      })
    }
    if (u.pathname.startsWith("/api/")) return route.fulfill({ status: 404, json: { error: "fixture" } })
    return route.continue()
  })
  await enPage.goto(`${base}/test/fixtures/handoff-card.html?en`)
  await enPage.waitForFunction(() => document.documentElement.lang === "en")
  await enPage.locator("[data-original-toggle]").waitFor()
  assert.ok((await enPage.locator("[data-original-toggle]").innerText()).includes("Show full message"))
  assert.ok((await enPage.locator("a[data-open-in-steve]").innerText()).includes("View conversation in Steve"))
  assert.ok((await enPage.locator("a[data-open-in-app]").innerText()).includes("Open in Feishu"))
  await enPage.locator("[data-original-toggle]").click()
  assert.ok((await enPage.locator("[data-original-toggle]").innerText()).includes("Show less"))
  assert.deepEqual(enErrors, [])
  await assertNoOverflow(enPage, "en-390")
  await enPage.close()

  console.log("decision-im-context: ok (1280/390, light/dark, zh/en, full expandable original, Steve jump + highlight)")
} finally {
  await browser.close()
}
