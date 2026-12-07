// Browser verification for #1211: Chat right rail renders open decisions (standalone and item-bound)
// through the shared DecisionCard, exposes a deep link to scroll and highlight the card on #/inbox,
// settles back to clean state after answering, and fits 1440 / 1066 / 390 light/dark without overflow.
import assert from "node:assert/strict"
import { mkdirSync } from "node:fs"
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright")
const browser = await chromium.launch({
  headless: true,
  ...(process.env.PLAYWRIGHT_EXECUTABLE ? { executablePath: process.env.PLAYWRIGHT_EXECUTABLE } : {}),
})
const base = process.env.STEVE_TEST_WEB || "http://127.0.0.1:5197"
const shots = process.env.STEVE_TEST_SHOTS || ""
if (shots) mkdirSync(shots, { recursive: true })

const TZ = "Asia/Shanghai"
const NOW = Date.UTC(2026, 11, 7, 6, 30, 0) // 14:30 Asia/Shanghai
const ws = { id: "ws_d1", name: "Acme Engineering", description: "", item_prefix: "ST", sort: 0, created: 0, role: "owner" }
const projects = [
  { id: "proj_bill", workspace_id: "ws_d1", name: "billing-api", description: "Billing service", device_id: "dev_1", path: "/srv/billing-api", kind: "git", worktree: false, default_bot: null, release: null, archived: false, created: 0, updated: 0 },
  { id: "proj_ops", workspace_id: "ws_d1", name: "ops-handbook", description: "Runbooks", device_id: "dev_1", path: "/srv/ops-handbook", kind: "git", worktree: false, default_bot: null, release: null, archived: false, created: 0, updated: 0 },
]
const bots = [
  { id: "steve", name: "Steve", role: "Assistant", main: true, harness: "claude", model: "claude-opus-4", rules: "", persona: "", proactive: 1, accept_mode: "manual", perm_mode: "ask", avatar: {}, default_project: null, prompt: null, device: null, enabled: true, revision: 1, updated: 0, workspaces: ["ws_d1"] },
  { id: "bot_claude", name: "Claude Code", role: "Engineer", main: false, harness: "claude", model: "claude-opus-4", rules: "", persona: "", proactive: 1, accept_mode: "manual", perm_mode: "ask", avatar: {}, default_project: null, prompt: null, device: null, enabled: true, revision: 1, updated: 0, workspaces: ["ws_d1"] },
]

const longIncomingText =
  "@你 麻烦确认一下今天 18:00 的账单服务灰度窗口：我们是沿用 B 组主备排班，还是临时切换成 C 组双人复核？另外风控希望在群里同步完整预案——灰度先放 10% 流量并稳定观察 15 分钟错误率和 P99 延迟，如果超时告警连续触发两次就直接按回滚脚本 v2 切回旧版，并同步测试与客服通道跟进反馈；确认无误后 18:30 再按既定节奏扩到 50%。今晚排班你是主值守，请看看这版口径能不能直接发出。"

const handoffQuestionText = [
  "「平台值班群」里 陈明 找你：今天傍晚的灰度变更窗口需要按哪个预案值守？",
  "为什么要你：你昨晚接手了账单服务的发布值守排班，需要确认是否直接发这份值守口径。",
  "可见范围：仅内部项目群可见，包含值班窗口与回滚联系路径。",
  "最近的对话：",
  "- 林远：昨晚压测通过后，风控侧也确认今天 18:00 后可以开灰度。",
  "- 陈明：收到，那今天傍晚的排班顺序还是按 B 组先上吗？",
  `→ 陈明：${longIncomingText}`,
].join("\n")

const initialDecisions = () => [
  ...Array.from({ length: 6 }, (_, idx) => ({
    id: `dc_fill_${idx + 1}`,
    ws: "ws_d1",
    kind: idx === 0 ? "approve" : "ask",
    subject_type: "item",
    subject_id: `ST-${210 + idx}`,
    item_id: `ST-${210 + idx}`,
    session_id: null,
    question: { kind: "raw", text: `历史占位决策 #${idx + 1}：确认批处理任务指标采样周期与告警阈值是否按 5 分钟聚合。` },
    draft: "",
    options: idx === 0 ? ["yes", "no"] : ["保持 5 分钟", "改回 1 分钟"],
    status: "open",
    result: null,
    requested_by: "steve",
    created: NOW - (60 - idx * 5) * 60_000,
    resolved: null,
    undo_until: null,
    space_id: null,
    tier: "decide",
    folded: null,
    revision: 1,
  })),
  {
    id: "dc_handoff",
    ws: "ws_d1",
    kind: "ask",
    subject_type: "chan_message",
    subject_id: "cm_in_handoff",
    item_id: null,
    session_id: null,
    question: { kind: "raw", text: handoffQuestionText },
    draft: "今晚 18:00 先按 B 组值守开启 10% 灰度，观察 15 分钟错误率和 P99；若连续触发两次超时告警，直接按回滚脚本 v2 切回旧版并同步状态。",
    options: ["send_draft", "verbatim", "to_item", "done", "instruct"],
    status: "open",
    result: null,
    requested_by: "steve",
    created: NOW - 4 * 60_000,
    resolved: null,
    undo_until: null,
    space_id: "sp_oncall",
    tier: "decide",
    folded: null,
    revision: 1,
  },
  {
    id: "dc_approve",
    ws: "ws_d1",
    kind: "approve",
    subject_type: "release",
    subject_id: "rel_301",
    item_id: "ST-301",
    session_id: null,
    question: { kind: "raw", text: "批准执行 ST-301 账单服务灰度发布并将变更合并至 release/2026-12-07 分支" },
    draft: "发布窗口：今日 18:00–18:30\n影响服务：billing-api 10% 灰度实例\n验证摘要：单元测试 142/142 通过，冒烟脚本全绿。",
    options: ["yes", "no"],
    status: "open",
    result: null,
    requested_by: "bot_claude",
    created: NOW - 2 * 60_000,
    resolved: null,
    undo_until: null,
    space_id: null,
    tier: "decide",
    folded: null,
    revision: 1,
  },
  {
    id: "dc_chan_app",
    ws: "ws_d1",
    kind: "approve",
    subject_type: "chan_message",
    subject_id: "cm_out_approve",
    item_id: null,
    session_id: null,
    question: { kind: "raw", text: "发送客户支持群的今晚维护窗口公告草稿" },
    draft: "各位好，我们计划于今晚 18:00 进行计费接口例行灰度升级，预计 30 分钟内完成，期间服务保持平滑可用。",
    options: ["yes", "no", "rewrite"],
    status: "open",
    result: null,
    requested_by: "steve",
    created: NOW - 1 * 60_000,
    resolved: null,
    undo_until: null,
    space_id: "sp_support",
    tier: "decide",
    folded: null,
    revision: 1,
  },
]

const initialItems = () => [
  ...Array.from({ length: 6 }, (_, idx) => ({
    id: `ST-${210 + idx}`,
    ws: "ws_d1",
    no: 210 + idx,
    title: `批处理指标任务 ${idx + 1}`,
    state: { kind: "active" },
    cycle: 1,
    revision: 1,
    delivery_revision: 0,
    delivery: [],
    waits: [`dc_fill_${idx + 1}`],
    op_blockers: [],
    priority: "low",
    star: false,
    archived: false,
    design_gate: false,
    project_id: "proj_ops",
    bot_id: "steve",
    source: "chat",
    created: NOW - (60 - idx * 5) * 60_000,
    updated: NOW - (60 - idx * 5) * 60_000,
    goals: 1,
    tags: [],
    plan_done: 1,
    plan_total: 2,
    detail_stamp: 0,
    has_branch: false,
  })),
  {
    id: "ST-301",
    ws: "ws_d1",
    no: 301,
    title: "账单服务灰度发布窗口确认",
    state: { kind: "active" },
    cycle: 1,
    revision: 1,
    delivery_revision: 0,
    delivery: [],
    waits: ["dc_approve"],
    op_blockers: [],
    priority: "high",
    star: true,
    archived: false,
    design_gate: false,
    project_id: "proj_bill",
    bot_id: "bot_claude",
    source: "chat",
    created: NOW - 30 * 60_000,
    updated: NOW - 2 * 60_000,
    goals: 1,
    tags: [],
    plan_done: 3,
    plan_total: 4,
    detail_stamp: 0,
    has_branch: true,
  },
]

const chatMessages = [
  { id: "m_origin_301", author: "me", text: "准备今晚 18:00 账单服务灰度，确认完指标后提审。", item_id: "ST-301", created: NOW - 31 * 60_000 },
  { id: "m_steve_301", author: "steve", text: "已完成压测对比与发布清单，等你确认后发布。", item_id: "ST-301", created: NOW - 3 * 60_000 },
]

function createHarnessState() {
  const decisions = initialDecisions()
  const items = initialItems()
  let rev = 1
  const decideCalls = []
  return {
    decisions,
    items,
    decideCalls,
    getRev: () => rev,
    answer(id, body) {
      const dec = decisions.find((d) => d.id === id)
      if (!dec) return null
      decideCalls.push({ id, ...body })
      rev++
      const choice = String(body.choice ?? "")
      dec.status = "resolved"
      dec.revision += 1
      dec.resolved = NOW + decideCalls.length * 1000
      dec.undo_until = NOW + 300_000
      dec.resolved_by = "u1"
      dec.result = { kind: "raw", choice, text: body.text ?? null }
      if (dec.item_id) {
        const it = items.find((i) => i.id === dec.item_id)
        if (it) it.waits = it.waits.filter((w) => w !== id)
      }
      return {
        rev,
        answer: {
          id: dec.id,
          revision: dec.revision,
          status: "resolved",
          kind: dec.kind,
          subject_type: dec.subject_type,
          result: { revision: dec.revision, choice },
        },
      }
    },
  }
}

async function mountApp(page, state, { theme = "light", lang = "zh-CN" } = {}) {
  await page.addInitScript(({ theme, lang }) => {
    localStorage.setItem("steve-lang", lang)
    localStorage.setItem("steve-onboarded", "1")
    localStorage.setItem("steve-theme", theme)
    localStorage.removeItem("steve-chat-rail")
  }, { theme, lang })

  await page.route((u) => u.pathname === "/auth/hello" || u.pathname.startsWith("/api/"), async (route) => {
    const req = route.request()
    const u = new URL(req.url())
    const p = u.pathname
    const json = (v, status = 200, headers = {}) =>
      route.fulfill({ status, headers, contentType: "application/json", body: JSON.stringify(v) }).catch(() => {})

    if (p === "/auth/hello") return json({ name: "steve", api: 2, version: "0.4.12", login: { token: false, oidc: false } })
    if (p === "/api/shell") {
      return json({
        version: "0.4.12",
        web_version: "0.4.12",
        owner: true,
        update: null,
        workspace: ws,
        workspaces: [ws],
        bots,
        allBots: bots.map((b) => ({ id: b.id, name: b.name, workspaces: ["ws_d1"] })),
        projects,
        tags: [],
        tagUses: {},
        settings: { theme, onboard: "done" },
        devices: [],
        runtimes: [],
        notifications: [],
        notifySeen: 0,
      })
    }
    if (p === "/api/snapshot") {
      const rev = state.getRev()
      return json({
        epoch: "ep_dec",
        rev,
        cursor: String(rev),
        views: {
          decision: state.decisions.filter((d) => d.status === "open"),
          item: state.items,
          session: [],
          message: { views: chatMessages, next: null, rev },
        },
      })
    }
    if (p === "/api/views") {
      const kind = u.searchParams.get("kind")
      const ids = (u.searchParams.get("ids") ?? "").split(",").filter(Boolean)
      const rev = state.getRev()
      if (kind === "decision") {
        const found = state.decisions.filter((d) => ids.includes(d.id))
        const missing = ids.filter((id) => !found.some((d) => d.id === id))
        return json({ rev, views: found, missing })
      }
      return json({ rev, views: [], missing: [] })
    }
    if (p === "/api/views/page") {
      const kind = u.searchParams.get("kind")
      const status = u.searchParams.get("status")
      const rev = state.getRev()
      if (kind === "decision" && status === "settled") {
        return json({ rev, views: state.decisions.filter((d) => d.status !== "open"), next: null })
      }
      return json({ rev, views: [], next: null })
    }
    if (p.startsWith("/api/decisions/") && req.method() === "POST") {
      const id = decodeURIComponent(p.slice("/api/decisions/".length))
      const body = req.postDataJSON() ?? {}
      const settled = state.answer(id, body)
      if (!settled) return json({ error: "not found" }, 404)
      return json(settled.answer, 200, { "x-steve-rev": String(settled.rev) })
    }
    if (p === "/api/chan-messages/cm_in_handoff/context") {
      return json({
        space: { id: "sp_oncall", name: "平台值班群", kind: "group", external: false, member_count: 14 },
        as_you: true,
        ai_mark: true,
        persona: null,
        text: state.decisions.find((d) => d.id === "dc_handoff")?.draft ?? "",
        why: "你昨晚接手了账单服务的发布值守排班，需要确认是否直接发这份值守口径。",
        disclosure: { verdict: "pass" },
        reply_to: { id: "cm_in_handoff", sender: "陈明", text: longIncomingText, at: NOW - 5 * 60_000 },
        before: [
          { id: "cm_prev_1", sender: "林远", text: "昨晚压测通过后，风控侧也确认今天 18:00 后可以开灰度。", at: NOW - 9 * 60_000 },
          { id: "cm_prev_2", sender: "陈明", text: "收到，那今天傍晚的排班顺序还是按 B 组先上吗？", at: NOW - 7 * 60_000 },
        ],
        open_url: "https://applink.feishu.cn/client/message/open?id=om_demo_1",
        open_provider: "feishu",
      })
    }
    if (p === "/api/chan-messages/cm_out_approve/context") {
      return json({
        space: { id: "sp_support", name: "客户支持值班群", kind: "group", external: true, member_count: 28 },
        as_you: false,
        ai_mark: false,
        persona: "Steve",
        text: state.decisions.find((d) => d.id === "dc_chan_app")?.draft ?? "",
        why: "涉及外部客户通道公告，发送前需要确认措辞与窗口时间。",
        disclosure: { verdict: "pass" },
        reply_to: { id: "cm_in_sup", sender: "周工", text: "今晚预计几点开始灰度维护？我们要在工单群同步公告。", at: NOW - 6 * 60_000 },
        before: [],
        open_url: "https://applink.feishu.cn/client/message/open?id=om_demo_2",
        open_provider: "feishu",
      })
    }
    if (/^\/api\/chan-messages\/[^/]+\/open-url$/.test(p)) {
      return json({ url: "https://applink.feishu.cn/client/message/open?id=om_demo_1", provider: "feishu" })
    }
    if (p === "/api/stream") return
    if (p === "/api/me") return json({ user: { id: "u1", name: "林远", email: "linyuan@example.test", role: "owner" }, version: "0.4.12", web_version: "0.4.12" })
    if (p === "/api/people/me/avatar") return route.fulfill({ status: 404, body: "" }).catch(() => {})
    if (p === "/api/plugins/themes") return json({ themes: [] })
    if (p === "/api/summary") return json({ ws: "ws_d1", workspace_name: ws.name, thinking: false, hold: null })
    if (p === "/api/notifications") return json([])
    if (p === "/api/conversations/channels") return json({ channels: [] })
    if (p === "/api/conversations") return json({ conversations: [], has_more: false, next_offset: null, total: 0 })
    if (p === "/api/calendar/sources") return json([])
    if (p === "/api/calendar/events") {
      return json({
        range: { from: "2026-12-07", to: "2026-12-08", tz: TZ, from_ms: NOW - 6 * 3600_000, to_ms: NOW + 30 * 3600_000 },
        events: [],
        calendars: [],
      })
    }
    if (p === "/api/digest/todos") return json({ todos: [] })
    if (p === "/api/settings/models") {
      return json({
        steve: { bot_id: "steve", name: "Steve", harness: "claude", model: "claude-opus-4", bot_effort: null, runs_on: "claude", models: ["claude-opus-4"], effort: null, note: null, model_note: null },
        harnesses: [],
        max: 3,
        purposes: [],
        agents: [],
      })
    }
    if (p === "/api/items/ST-301") {
      return json({
        id: "ST-301",
        source: ["chat", "chat"],
        cwd: "/srv/billing-api",
        branch: "release/2026-12-07",
        plan: [
          { step: "运行账单服务全量单测", done: true },
          { step: "完成预发环境回放压测", done: true },
          { step: "整理 18:00 灰度窗口操作清单", done: true },
          { step: "等待灰度发布批准并执行合入", done: false },
        ],
        goalsList: [{ version: 1, text: "账单服务灰度发布窗口确认", created: NOW - 30 * 60_000 }],
        planRounds: [],
        timeline: [{ id: 1, ts: NOW - 3 * 60_000, actor: "bot_claude", kind: "progress", text: "准备就绪，等待发布审批", session_id: null }],
        artifacts: [],
        decisions: state.decisions.filter((d) => d.item_id === "ST-301"),
        dependents: [],
        annotations: [],
        thread: { follow: true, origin_msg: "m_origin_301" },
      })
    }
    if (/^\/api\/items\/ST-\d+$/.test(p)) {
      const id = p.split("/").pop()
      return json({
        id,
        source: ["chat", "chat"],
        cwd: "/srv/ops-handbook",
        branch: null,
        plan: [],
        goalsList: [],
        planRounds: [],
        timeline: [],
        artifacts: [],
        decisions: [],
        dependents: [],
        annotations: [],
        thread: null,
      })
    }
    if (/^\/api\/items\/[^/]+\/git$/.test(p)) {
      return json({ status: "no_branch", branch: null, base: null, worktree: null, head: null, dirty: false, dirty_files: 0, merged: false, commits: [], total_commits: 0, omitted_commits: 0, files: [], total_files: 0, omitted_files: 0, total_added: 0, total_removed: 0, truncated: false })
    }
    return json({}, 404)
  })
}

async function assertRightRailFits(page, label) {
  await page.waitForFunction(() => {
    const card = document.querySelector('[data-chat-right-decision] [data-decision-id]')
    if (!card) return false
    const wrap = card.closest('.ui-dcc, .steve-ap, [data-slot="card"]') ?? card
    return Number(getComputedStyle(wrap).opacity) === 1
  })
  const result = await page.evaluate(() => {
    const docOverflow = document.documentElement.scrollWidth > window.innerWidth + 1
    const pane =
      document.querySelector('[data-chat-right-panel="overview"]') ??
      document.querySelector('[data-rail="sheet"]') ??
      document.querySelector('[data-rail="aside"]')
    const paneRect = pane?.getBoundingClientRect()
    const paneOverflow = pane ? pane.scrollWidth > pane.clientWidth + 1 : false
    const railCard = document.querySelector('[data-chat-right-decision] [data-decision-id]')
    const buttons = railCard ? [...railCard.querySelectorAll('button, a, [role="option"]')] : []
    const clipped = []
    if (paneRect) {
      for (const el of buttons) {
        const r = el.getBoundingClientRect()
        if (r.width === 0 || r.height === 0) continue
        if (r.right > paneRect.right + 1 || r.left < paneRect.left - 1) {
          clipped.push({ text: (el.textContent || "").trim().slice(0, 32), left: r.left, right: r.right, paneLeft: paneRect.left, paneRight: paneRect.right })
        }
      }
    }
    return { docOverflow, paneOverflow, clipped }
  })
  assert.equal(result.docOverflow, false, `${label}: document horizontal overflow`)
  assert.equal(result.paneOverflow, false, `${label}: right panel horizontal overflow`)
  assert.deepEqual(result.clipped, [], `${label}: clipped decision card controls`)
}

async function closeMobileSheetIfOpen(page) {
  const sheet = page.locator('[data-rail="sheet"]')
  if ((await sheet.count()) === 0) return
  await sheet.locator('[data-chat-right-clear]').click()
  await page.keyboard.press("Escape")
  await sheet.waitFor({ state: "detached" })
}

async function openDecisionRow(page, id, width) {
  if (width < 1024) {
    await closeMobileSheetIfOpen(page)
    await page.setViewportSize({ width: 1280, height: 844 })
    await page.locator(`[data-chat-todo-row="decision:${id}"] a`).click()
    await page.locator(`[data-chat-right-decision] [data-decision-id="${id}"]`).waitFor()
    await page.setViewportSize({ width, height: 844 })
    await page.waitForFunction(
      (targetId) => Boolean(document.querySelector(`[data-rail="sheet"] [data-chat-right-decision] [data-decision-id="${targetId}"]`)) || Boolean(document.querySelector('[data-rail-toggle]')),
      id,
    )
    if ((await page.locator('[data-rail="sheet"]').count()) === 0) {
      await page.locator("[data-rail-toggle]").click()
    }
    await page.locator(`[data-rail="sheet"] [data-chat-right-decision] [data-decision-id="${id}"]`).waitFor()
    return
  }
  await page.locator(`[data-chat-todo-row="decision:${id}"] a`).click()
  await page.locator(`[data-chat-right-decision] [data-decision-id="${id}"]`).waitFor()
}

async function assertInboxScrolledAndFocused(page, id, label) {
  const card = page.locator(`[data-inbox-decision="${id}"][data-decision-focused="true"], [data-decision-id="${id}"][data-decision-focused="true"]`).first()
  await card.waitFor()
  await page.waitForFunction((targetId) => {
    const el =
      document.querySelector(`[data-inbox-decision="${targetId}"][data-decision-focused="true"]`) ??
      document.querySelector(`[data-decision-id="${targetId}"][data-decision-focused="true"]`)
    if (!el) return false
    const rect = el.getBoundingClientRect()
    return rect.top >= -4 && rect.top < window.innerHeight && rect.bottom > 0
  }, id)
  const navActiveCount = await page
    .locator('[data-nav="inbox"][aria-current="page"], [data-tab="inbox"][aria-current="page"]')
    .count()
  assert.ok(navActiveCount >= 1, `${label}: sidebar/tab inbox item must be current`)
}

const errors = []

try {
  /* ── 1. End-to-end channel-reply handoff flow + item approval flow ── */
  {
    const state = createHarnessState()
    const ctx = await browser.newContext({
      viewport: { width: 1440, height: 900 },
      colorScheme: "light",
      reducedMotion: "reduce",
      locale: TZ === "Asia/Shanghai" ? "zh-CN" : "en-US",
      timezoneId: TZ,
    })
    const page = await ctx.newPage()
    page.setDefaultTimeout(12_000)
    await page.clock.setFixedTime(NOW)
    page.on("pageerror", (e) => errors.push(`flow: ${e.message}`))
    await mountApp(page, state, { theme: "light" })

    await page.goto(`${base}/#/`)
    await page.locator('[data-chat-todo-row="decision:dc_handoff"]').waitFor()
    await page.locator('[data-chat-todo-row="decision:dc_approve"]').waitFor()

    // 1a. Open channel-reply handoff decision from left rail 「待我决定」
    await openDecisionRow(page, "dc_handoff", 1440)
    const handoffCard = page.locator('[data-chat-right-decision] [data-decision-id="dc_handoff"]')
    await handoffCard.locator("[data-handoff-preview]").waitFor()
    await handoffCard.locator("[data-card-source]").waitFor()
    await handoffCard.locator('[data-original-collapsed="true"]').waitFor()
    await handoffCard.locator("[data-card-draft]").waitFor()
    await handoffCard.locator("[data-card-context]").waitFor()
    await handoffCard.locator("[data-reply-history]").waitFor()
    await handoffCard.locator("[data-open-in-steve]").waitFor()
    await handoffCard.locator("[data-open-in-app]").waitFor()
    for (const opt of ["send_draft", "verbatim", "to_item", "done"]) {
      await handoffCard.locator(`[data-option="${opt}"]`).waitFor()
    }
    await handoffCard.locator('[data-option-words="instruct"]').waitFor()

    // Expand then collapse long original message inside panel
    await handoffCard.locator("[data-original-toggle]").click()
    assert.equal(await handoffCard.locator('[data-original-collapsed="true"]').count(), 0, "expanded original message removes collapsed marker")
    await handoffCard.locator("[data-original-toggle]").click()
    await handoffCard.locator('[data-original-collapsed="true"]').waitFor()

    // Header has quiet link to #/inbox?focus=dc_handoff and no duplicate open-detail button
    const headerInboxHref = await page.locator("[data-chat-right-open-inbox]").getAttribute("href")
    assert.equal(headerInboxHref, "#/inbox?focus=dc_handoff")
    assert.equal(await page.locator("[data-chat-right-open-detail]").count(), 0)
    await assertRightRailFits(page, "dc_handoff-1440-light")

    // 1b. Pre-pollute #/inbox state (done tab & approve filter chip), then jump via panel link
    await page.goto(`${base}/#/inbox`)
    await page.locator('[data-inbox-decision="dc_handoff"]').waitFor()
    // Switch to Done tab first
    await page.locator('[data-seg="done"]').click()
    await page.goto(`${base}/#/`)
    await openDecisionRow(page, "dc_handoff", 1440)
    await page.locator("[data-chat-right-open-inbox]").click()
    assert.ok(page.url().includes("#/inbox?focus=dc_handoff"), `expected inbox focus url, got ${page.url()}`)
    await assertInboxScrolledAndFocused(page, "dc_handoff", "deep-link-from-done-tab")

    // Also test resetting type filter chip ("审批") before deep-link jump
    await page.locator('[data-seg="审批"]').click()
    await page.goto(`${base}/#/`)
    await openDecisionRow(page, "dc_handoff", 1440)
    await page.locator("[data-chat-right-open-inbox]").click()
    await assertInboxScrolledAndFocused(page, "dc_handoff", "deep-link-from-type-filter")

    // 1c. Answer "发这条草稿" inside the right panel -> left-rail row leaves and panel clears cleanly
    await page.goto(`${base}/#/`)
    await openDecisionRow(page, "dc_handoff", 1440)
    await handoffCard.locator('[data-option="send_draft"]').click()
    await page.waitForFunction(() => !document.querySelector('[data-chat-todo-row="decision:dc_handoff"]'))
    assert.equal(state.decideCalls.at(-1)?.id, "dc_handoff")
    assert.equal(state.decideCalls.at(-1)?.choice, "send_draft")
    await page.locator('[data-chat-right-panel="today"]').waitFor()
    assert.equal(await page.locator('[data-decision-id="dc_handoff"]').count(), 0)

    // 2a. Open item-bound approval decision ST-301 / dc_approve from left rail 「待我决定」
    await openDecisionRow(page, "dc_approve", 1440)
    const approveCard = page.locator('[data-chat-right-decision] [data-decision-id="dc_approve"]')
    await approveCard.locator("[data-approve]").waitFor()
    await approveCard.locator("[data-reject]").waitFor()
    await approveCard.locator("[data-reject-reason]").waitFor()
    assert.equal(await page.locator("[data-chat-right-open-inbox]").getAttribute("href"), "#/inbox?focus=dc_approve")
    await page.locator("[data-chat-right-open-detail]").waitFor()
    await assertRightRailFits(page, "dc_approve-1440-light")

    // Deep link to #/inbox?focus=dc_approve
    await page.locator("[data-chat-right-open-inbox]").click()
    assert.ok(page.url().includes("#/inbox?focus=dc_approve"), `expected approval focus url, got ${page.url()}`)
    await assertInboxScrolledAndFocused(page, "dc_approve", "deep-link-approval")

    // 2b. Approve dc_approve inside the right panel -> left-rail row leaves, panel shows settled banner & opens #/inbox Done tab
    await page.goto(`${base}/#/`)
    await openDecisionRow(page, "dc_approve", 1440)
    await page.locator('[data-chat-right-decision] [data-decision-id="dc_approve"] [data-approve]').click()
    await page.waitForFunction(() => !document.querySelector('[data-chat-todo-row="decision:dc_approve"]'))
    assert.equal(state.decideCalls.at(-1)?.id, "dc_approve")
    assert.equal(state.decideCalls.at(-1)?.choice, "yes")
    await page.locator('[data-chat-right-decision-settled="dc_approve"]').waitFor()
    assert.equal(await page.locator('[data-chat-right-decision] [data-decision-id="dc_approve"]').count(), 0)

    // Clicking settled link jumps straight to #/inbox Done tab with the row expanded & highlighted
    await page.locator('[data-chat-right-decision-settled="dc_approve"] a').click()
    await assertInboxScrolledAndFocused(page, "dc_approve", "deep-link-settled-approval")

    await ctx.close()
  }

  /* ── 2. Responsive layout + light/dark screenshot comparison across 1440 / 1066 / 390 ── */
  const viewports = [
    { name: "1440", width: 1440, height: 900 },
    { name: "1066", width: 1066, height: 820 },
    { name: "390", width: 390, height: 844 },
  ]
  for (const theme of ["light", "dark"]) {
    for (const vp of viewports) {
      const state = createHarnessState()
      const ctx = await browser.newContext({
        viewport: { width: vp.width, height: vp.height },
        colorScheme: theme,
        reducedMotion: "reduce",
        locale: "zh-CN",
        timezoneId: TZ,
      })
      const page = await ctx.newPage()
      page.setDefaultTimeout(12_000)
      await page.clock.setFixedTime(NOW)
      page.on("pageerror", (e) => errors.push(`${vp.name}-${theme}: ${e.message}`))
      await mountApp(page, state, { theme })

      await page.goto(`${base}/#/`)
      await page.evaluate(() => document.fonts.ready)

      // Channel reply handoff card in right rail
      await openDecisionRow(page, "dc_handoff", vp.width)
      await page.locator('[data-chat-right-decision] [data-decision-id="dc_handoff"] [data-open-in-steve]').waitFor()
      await assertRightRailFits(page, `channel-reply-${vp.name}-${theme}`)
      if (shots) await page.screenshot({ path: `${shots}/channel-reply-rail-${vp.name}-${theme}.png`, animations: "disabled" })

      // Item approval card in right rail
      await openDecisionRow(page, "dc_approve", vp.width)
      await page.locator('[data-chat-right-decision] [data-decision-id="dc_approve"] [data-approve]').waitFor()
      await assertRightRailFits(page, `approval-${vp.name}-${theme}`)
      if (shots) await page.screenshot({ path: `${shots}/approval-rail-${vp.name}-${theme}.png`, animations: "disabled" })

      if (vp.name === "1440" || vp.name === "390") {
        await openDecisionRow(page, "dc_chan_app", vp.width)
        await page.locator('[data-chat-right-decision] [data-decision-id="dc_chan_app"] [data-channel-links]').waitFor()
        await assertRightRailFits(page, `chan-approval-${vp.name}-${theme}`)
        if (shots) await page.screenshot({ path: `${shots}/chan-approval-rail-${vp.name}-${theme}.png`, animations: "disabled" })

        await page.goto(`${base}/#/inbox?focus=dc_handoff`)
        await assertInboxScrolledAndFocused(page, "dc_handoff", `inbox-handoff-${vp.name}-${theme}`)
        if (shots) await page.screenshot({ path: `${shots}/inbox-channel-reply-${vp.name}-${theme}.png`, animations: "disabled" })

        await page.goto(`${base}/#/inbox?focus=dc_approve`)
        await assertInboxScrolledAndFocused(page, "dc_approve", `inbox-approval-${vp.name}-${theme}`)
        if (shots) await page.screenshot({ path: `${shots}/inbox-approval-${vp.name}-${theme}.png`, animations: "disabled" })
      }

      await ctx.close()
    }
  }

  assert.deepEqual(errors, [], `unexpected page errors: ${errors.join("; ")}`)
} finally {
  await browser.close()
}
