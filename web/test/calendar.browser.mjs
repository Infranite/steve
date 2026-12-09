// The calendar page: the full app with isolated, synthetic API fixtures (never a real Hub). Day, week, 3-day and agenda
// views, an event's details, the sources, the day's summary, the sidebar's next meeting, the page without a calendar.
// STEVE_TEST_WEB: the web dev server; STEVE_TEST_SHOTS: a directory for screenshots.
import assert from "node:assert/strict"
import { mkdir } from "node:fs/promises"
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright")
const browser = await chromium.launch({ headless: true, ...(process.env.PLAYWRIGHT_EXECUTABLE ? { executablePath: process.env.PLAYWRIGHT_EXECUTABLE } : {}) })
const base = process.env.STEVE_TEST_WEB || "http://127.0.0.1:5215", shots = process.env.STEVE_TEST_SHOTS
if (shots) await mkdir(shots, { recursive: true })

/* the reader's zone is Asia/Shanghai; Wednesday 18 November 2026, 10:12 there */
const TZ = "Asia/Shanghai"
const at = (d, h = 0, m = 0) => Date.UTC(2026, 10, d, h - 8, m)
const NOW = at(18, 10, 12)
const pad = (n) => String(n).padStart(2, "0")
const local = (ms) => { const d = new Date(ms + 8 * 3_600_000); return `${d.getUTCFullYear()}-${pad(d.getUTCMonth() + 1)}-${pad(d.getUTCDate())} ${pad(d.getUTCHours())}:${pad(d.getUTCMinutes())}` }
const ws = { id: "ws_1", name: "Sample space", description: "", item_prefix: "ST", sort: 0, created: 0 }
const state = { version: "fixture", web_version: "fixture", owner: false, workspace: ws, workspaces: [ws], items: [], decisions: [], recent: [], bots: [], allBots: [], projects: [], tags: [], tagUses: {}, thread: [], settings: { theme: "light" }, sessions: [], devices: [], runtimes: [], notifications: [], notifySeen: 0 }

const cal = (id, name, extra = {}) => ({ id, connection_id: "conn_ics", name, color: null, color_set: false, kind: "primary", role: "owner", share: "private", party_id: "p_me", party_name: "Morgan", party_set: true, mine: true, scope: "mine", detail: "full", enabled: true, tz: TZ, synced_at: NOW - 2 * 60_000, sync_state: "ok", sync_error: null, gone: false, ...extra })
function sources() {
  return [
    { connection_id: "conn_ics", adapter: "ics", status: "active", features: [], ics: { subscribed: true, file: null }, calendars: [cal("cal_work", "工作"), cal("cal_home", "个人")] },
    { connection_id: "conn_team", adapter: "ics", status: "active", features: [], ics: { subscribed: true, file: null }, calendars: [
      cal("cal_team", "团队", { connection_id: "conn_team", sync_state: "error", sync_error: "连接超时", synced_at: NOW - 3 * 3_600_000 }),
      cal("cal_allhands", "全员大会 All-Hands", { connection_id: "conn_team", color: "#ef4444", kind: "subscribed", role: "reader", party_id: null, party_name: null, party_set: false, mine: false, scope: "subscribed", detail: "full" }),
      cal("cal_holidays", "中国大陆公共日历", { connection_id: "conn_team", color: "#10b981", kind: "subscribed", role: "reader", party_id: null, party_name: null, party_set: false, mine: false, scope: "subscribed", detail: "full" }),
      cal("cal_chen", "陈默 · 工作", { connection_id: "conn_team", party_id: "p_chen", party_name: "陈默", mine: false, scope: "person", detail: "busy", role: "free_busy" }),
      cal("cal_fb_unassigned", "未关联忙闲日历", { connection_id: "conn_team", party_id: null, party_name: null, party_set: false, mine: false, scope: "unassigned", detail: "busy", role: "free_busy" }),
    ] },
  ]
}
const CAL_META = {
  cal_work: { name: "工作", scope: "mine", color: null },
  cal_home: { name: "个人", scope: "mine", color: null },
  cal_team: { name: "团队", scope: "mine", color: null },
  cal_allhands: { name: "全员大会 All-Hands", scope: "subscribed", color: "#ef4444" },
  cal_holidays: { name: "中国大陆公共日历", scope: "subscribed", color: "#10b981" },
}
let seq = 0
const ev = (d, h, m, h2, m2, title, extra = {}) => {
  const s = at(d, h, m), e = at(d, h2, m2), c = extra.cal ?? "cal_work", meta = CAL_META[c]
  return { id: extra.id ?? "ev_" + ++seq, meeting_id: null, calendar: { id: c, name: meta.name, color: meta.color, scope: meta.scope }, title, all_day: false, start_ms: s, end_ms: e, start: local(s), end: local(e), status: "confirmed", busy_only: false, version: 1, ...extra, cal: undefined }
}
function events() {
  seq = 0
  const xs = []
  for (const d of [16, 17, 18, 19, 20]) xs.push(ev(d, 9, 30, 9, 45, "站会 · 平台组", { attendees: 6, location: "3 楼小会议室" }))
  xs.push(ev(16, 11, 0, 12, 0, "招聘面试 · 后端"), ev(16, 15, 0, 16, 0, "合作周会", { cal: "cal_team" }))
  xs.push(ev(17, 13, 0, 14, 0, "1:1 陈默"), ev(17, 15, 0, 16, 0, "季度 All-Hands", { id: "ev_ah", cal: "cal_allhands", my_rsvp: "needs_action" }))
  xs.push(ev(18, 10, 30, 11, 30, "远帆资本 · Q4 沟通", { id: "ev_yf", meeting_url: "https://meet.example/q4", location: "线上", attendees: 4, also_in: ["团队"], organizer: { name: null, email: null, party_id: "p_me", me: true } }))
  xs.push(ev(18, 12, 0, 13, 0, "午饭 · 林舟", { cal: "cal_home" }))
  xs.push(ev(18, 14, 0, 15, 0, "Hub 协调器评审", { id: "ev_hub", conflicts_with: ["ev_nb"] }))
  xs.push(ev(18, 14, 30, 15, 0, "北岸科技 · 接口对齐", { id: "ev_nb", my_rsvp: "needs_action", status: "tentative", conflicts_with: ["ev_hub"] }))
  xs.push(ev(18, 16, 0, 17, 0, "专注 · 写 Q4 复盘初稿"))
  xs.push(ev(18, 19, 0, 20, 0, "家长会", { cal: "cal_home" }))
  xs.push(ev(19, 10, 0, 11, 0, "设计评审 · 待办页"), ev(19, 13, 30, 14, 0, "供应商介绍", { my_rsvp: "declined" }), ev(19, 15, 0, 16, 0, "季度预算", { cal: "cal_team" }))
  xs.push(ev(20, 11, 0, 12, 0, "周会 · 平台组"), { ...ev(20, 0, 0, 0, 0, "发布日", { id: "ev_rel", cal: "cal_holidays" }), all_day: true, start: "2026-11-20", end: "2026-11-20" })
  xs.push({ ...ev(16, 0, 0, 0, 0, "核心链路封禁窗", { id: "ev_freeze", cal: "cal_holidays" }), all_day: true, start: "2026-11-16", end: "2026-11-18" })
  xs.push(ev(21, 10, 0, 12, 0, "羽毛球", { cal: "cal_home" }))
  return xs
}
const PAUSED_AT = at(18, 9, 52)
const detail = (e) => ({ ...e, attendees: e.id === "ev_yf" ? [
  { party_id: "p_me", email: "morgan@example.com", name: "Morgan", ext_ref: null, rsvp: "accepted", organizer: true, optional: false, is_self: true },
  { party_id: "p_zhou", email: "zhou@partner.example", name: "周可", ext_ref: null, rsvp: "accepted", organizer: false, optional: false, is_self: false },
  { party_id: null, email: "xu@partner.example", name: "许岚", ext_ref: null, rsvp: "tentative", organizer: false, optional: false, is_self: false },
  { party_id: "p_lin", email: null, name: "林舟", ext_ref: null, rsvp: "needs_action", organizer: false, optional: true, is_self: false },
] : [], excerpt: e.id === "ev_yf" ? "议程：\n1. Q3 收入口径\n2. 下一轮时间表" : undefined, as_of: local(e.id.startsWith("ev_p_") ? PAUSED_AT : NOW - 2 * 60_000) })

let n = 0
const todo = (text, extra = {}) => ({ id: "td_" + ++n, text, state: "open", item_id: null, matter: null, due: null, due_quote: null, due_kind: null, due_date: null, origin: { kind: "requested", by: "owner" }, writer: "reader", created: 0, updated: 0, closed: null, kind: "todo", parent: null, target_date: null, remind_at: null, snooze_until: null, block_event: null, pri: 0, star: false, recur: null, progress: null, sources: [], people: [], ...extra })
const todos = () => { n = 0; return [
  todo("回复周可「Q3 数据口径确认」", { due_date: "2026-11-16" }),
  todo("报销单提交", { due: at(18, 18) }),
  todo("给陈默写 1:1 反馈", { due_date: "2026-11-19" }),
  todo("Hub 协调器上线", { id: "goal1", kind: "goal", target_date: "2026-11-20", progress: { done: 3, open: 7, dropped: 0, total: 10, pct: 30 } }),
] }

const errors = []
function paused19Sources() {
  const cals = [
    cal("cal_p_work", "工作 · 平台组", { connection_id: "con_plugin_cal", synced_at: PAUSED_AT }),
    cal("cal_p_home", "个人日程", { connection_id: "con_plugin_cal", synced_at: PAUSED_AT }),
  ]
  for (let i = 1; i <= 15; i++) {
    cals.push(
      cal(`cal_p_sub_${i}`, `共享日历 ${i}`, {
        connection_id: "con_plugin_cal",
        color: i % 2 === 0 ? "#8b5cf6" : "#10b981",
        kind: "subscribed",
        role: "reader",
        party_id: null,
        party_name: null,
        party_set: false,
        mine: false,
        scope: "subscribed",
        detail: "full",
        synced_at: PAUSED_AT,
      }),
    )
  }
  cals.push(
    cal("cal_p_chen", "陈默 · 工作", {
      connection_id: "con_plugin_cal",
      party_id: "p_chen",
      party_name: "陈默",
      mine: false,
      scope: "person",
      detail: "busy",
      role: "free_busy",
      synced_at: PAUSED_AT,
    }),
    cal("cal_p_unassigned", "未关联忙闲日历", {
      connection_id: "con_plugin_cal",
      party_id: null,
      party_name: null,
      party_set: false,
      mine: false,
      scope: "unassigned",
      detail: "busy",
      role: "free_busy",
      synced_at: PAUSED_AT,
    }),
  )
  return [
    {
      connection_id: "con_plugin_cal",
      adapter: "ext_ws",
      status: "paused",
      read_only: true,
      last_synced_at: PAUSED_AT,
      features: ["instances", "ical_uid"],
      ics: null,
      calendars: cals,
    },
  ]
}
function paused19Events() {
  const xs = []
  const meta = {
    cal_p_work: { name: "工作 · 平台组", scope: "mine", color: null },
    cal_p_home: { name: "个人日程", scope: "mine", color: null },
    cal_p_sub_1: { name: "共享日历 1", scope: "subscribed", color: "#10b981" },
    cal_p_sub_2: { name: "共享日历 2", scope: "subscribed", color: "#8b5cf6" },
  }
  for (let i = 0; i < 24; i++) {
    const day = 18 + (i % 5)
    const hour = 9 + Math.floor(i / 5) * 2
    const cid = i % 4 === 0 ? "cal_p_work" : i % 4 === 1 ? "cal_p_home" : i % 4 === 2 ? "cal_p_sub_1" : "cal_p_sub_2"
    const s = at(day, hour, 0), e = at(day, hour + 1, 0)
    xs.push({
      id: `ev_p_${i}`,
      meeting_id: null,
      calendar: { id: cid, ...meta[cid] },
      title: `暂停缓存日程 ${i + 1}`,
      all_day: false,
      start_ms: s,
      end_ms: e,
      start: local(s),
      end: local(e),
      status: "confirmed",
      busy_only: false,
      version: 1,
    })
  }
  return xs
}

/* mode: "full" (the fixture above), "none" (no source yet), "fail" (calendar API returns 404),
 * "paused19" (one paused IM+calendar connection with 19 calendars & 24 events),
 * "partialPaused" (one active ICS connection + one paused 19-calendar connection) */
async function open({ theme = "light", width = 1440, hash = "/#/calendar", lang = "zh-CN", mode = "full", zone = TZ, rangeTz = TZ, extraEvents = [], holdEventsFor = null, failEventsFor = null, delayDetailFor = null } = {}) {
  const isPaused19 = mode === "paused19"
  const partialPaused = () => paused19Sources().map((s) => ({
    ...s,
    calendars: s.calendars.map((c) => (c.id === "cal_p_work" ? { ...c, sync_state: "error", sync_error: "stale before pause" } : c)),
  }))
  const initSources = isPaused19 ? paused19Sources() : mode === "partialPaused" ? [sources()[0], ...partialPaused()] : sources()
  const initEvents = isPaused19 ? paused19Events() : mode === "partialPaused" ? [...events(), ...paused19Events()] : [...events(), ...extraEvents]
  const m = { calls: [], sources: initSources, events: initEvents, todos: todos() }
  let markEventsRequested = () => {}
  let releaseEvents = () => {}
  let eventsRequested = Promise.resolve()
  let eventsGate = Promise.resolve()
  if (holdEventsFor) {
    eventsRequested = new Promise((r) => { markEventsRequested = r })
    eventsGate = new Promise((r) => { releaseEvents = r })
  }
  const page = await browser.newPage({ viewport: { width, height: 1000 }, colorScheme: theme, reducedMotion: "reduce", locale: lang, timezoneId: zone })
  page.setDefaultTimeout(12000)
  await page.clock.setFixedTime(NOW)
  page.on("pageerror", (e) => errors.push(e.message))
  await page.addInitScript(({ theme, lang }) => { localStorage.setItem("steve-lang", lang); localStorage.setItem("steve-onboarded", "1"); localStorage.setItem("steve-theme", theme); document.addEventListener("DOMContentLoaded", () => document.documentElement.classList.toggle("dark", theme === "dark")) }, { theme, lang })
  await page.route((url) => url.pathname === "/auth/hello" || url.pathname.startsWith("/api/"), async (route) => {
    const req = route.request(), url = new URL(req.url()), path = url.pathname, method = req.method()
    const body = req.postData() ? req.postDataJSON() : null
    m.calls.push({ method, path: path + url.search, body })
    const json = (value, status = 200) => route.fulfill({ status, contentType: "application/json", body: JSON.stringify(value) }).catch(() => {})
    if (path === "/auth/hello") return json({ name: "steve", api: 2, version: "fixture", login: { token: true, oidc: false } })
    if (path === "/api/shell") return json({ ...state, settings: { theme } })
    if (path === "/api/me") return json({ user: { id: "reader", name: "Morgan", email: null, role: "member" }, version: "fixture", web_version: "fixture" })
    if (path === "/api/plugins/themes") return json({ themes: [] })
    if (path === "/api/onboard") return json({ state: "done" })
    if (path === "/api/digest/todos") return json({ todos: m.todos })
    if (path.startsWith("/api/calendar/")) {
      if (mode === "fail") return json({}, 404)
      if (path === "/api/calendar/sources") return json(mode === "none" ? [] : m.sources)
      const sync = /^\/api\/calendar\/sources\/([^/]+)\/sync$/.exec(path)
      if (sync) {
        const hit = m.sources.find((s) => s.connection_id === sync[1])
        if (hit && (hit.status === "paused" || hit.read_only)) return json({ error: "connection paused", reason: "calendar.paused" }, 409)
        return json(hit)
      }
      const editCal = /^\/api\/calendar\/calendars\/([^/]+)$/.exec(path)
      if (editCal && method === "PATCH") {
        const cid = decodeURIComponent(editCal[1])
        for (const s of m.sources) {
          const hit = s.calendars.find((c) => c.id === cid)
          if (hit) {
            if (s.status === "paused" || s.read_only) return json({ error: "connection paused", reason: "calendar.paused" }, 409)
            if ("color" in (body ?? {})) {
              hit.color = body.color
              hit.color_set = body.color != null
            }
            return json(hit)
          }
        }
        return json({ error: "not found" }, 404)
      }
      if (path === "/api/calendar/events") {
        const from = url.searchParams.get("from") ?? "2026-11-18", to = url.searchParams.get("to") ?? from
        if (holdEventsFor && from === holdEventsFor) {
          markEventsRequested()
          await eventsGate
        }
        if (failEventsFor && from === failEventsFor) return json({ error: "calendar upstream failed" }, 500)
        const inRange = m.events.filter((e) => (e.all_day ? e.end >= from && e.start <= to : e.start.slice(0, 10) <= to && e.end.slice(0, 10) >= from))
        return json({ range: { from: from + " 00:00", to: to + " 24:00", tz: rangeTz, from_ms: 0, to_ms: 0 }, events: mode === "none" ? [] : inRange, calendars: [] })
      }
      const one = /^\/api\/calendar\/events\/([^/]+)$/.exec(path)
      if (one) {
        const id = decodeURIComponent(one[1])
        if (delayDetailFor && id === delayDetailFor) await new Promise((r) => setTimeout(r, 150))
        const e = m.events.find((x) => x.id === id)
        return e ? json(detail(e)) : json({ error: "没有这个日程" }, 404)
      }
      if (path === "/api/calendar/find-time") return json({ range: {}, duration_min: body.duration_min, slots: [[11, 30], [13, 0], [17, 0]].map(([h, mm]) => ({ start: "", end: "", start_ms: at(18, h, mm), end_ms: at(18, h, mm + 30), why: [] })) })
    }
    return json({ error: "fixture route absent" }, 404)
  })
  await page.goto(base + hash)
  return { page, m, eventsRequested, releaseEvents }
}
const fits = async (page) => assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), "no horizontal overflow")
const shot = async (page, name) => { await fits(page); if (shots) await page.screenshot({ path: `${shots}/${name}.png`, fullPage: true }) }
const ids = (page, sel, attr) => page.locator(sel).evaluateAll((xs, a) => xs.map((x) => x.getAttribute(a)), attr)

try {
  /* every view in both themes, wide and on a phone */
  for (const theme of ["light", "dark"]) {
    {
      const { page, m } = await open({ theme })
      await page.locator('[data-cal-view="day"][data-cal-ready="true"] [data-cal-event="ev_yf"]').waitFor()
      assert.equal(await page.locator("[data-nav-next]").innerText(), "10:30", "the sidebar names the next meeting's time")
      assert.equal(await page.locator("[data-cal-label]").innerText(), "11月18日 周三")
      assert.equal(await page.locator('[data-cal-event="ev_nb"]').getAttribute("data-cal-invite"), "true")
      assert.equal(await page.locator("[data-cal-conflict]").count(), 2)
      await page.locator("[data-cal-now]").waitFor()
      assert.equal(await page.locator("[data-cal-tz-badge]").innerText(), "GMT+8")
      assert.equal(await page.locator("[data-cal-now-label]").innerText(), "10:12")
      assert.ok((await page.locator("[data-cal-scroll]").evaluate((el) => el.scrollTop)) >= 300, "24h timeline auto-scrolls to working hours")
      assert.equal(await page.locator('[data-cal-event="ev_yf"] [data-cal-event-loc]').innerText(), "线上", "60m event block renders location")
      assert.equal(await page.locator("[data-cal-sum-head]").innerText(), "7 场会，1 处冲突，1 个邀请等你回复，1 个待办到期，1 个逾期。")
      assert.match(await page.locator('[data-cal-sum="meetings"]').innerText(), /14:00 与 14:30 冲突/)
      assert.match(await page.locator('[data-cal-sum="free"]').innerText(), /11:30–12:00，13:00–13:30，17:00–17:30/)
      assert.match(await page.locator('[data-cal-sum="goals"]').innerText(), /Hub 协调器上线 30% · 11月20日/)
      assert.match(await page.locator('[data-cal-next="ev_yf"]').innerText(), /18 分钟后 · 10:30/)
      assert.equal(await page.locator('[data-cal-next="ev_yf"] [data-cal-join]').getAttribute("href"), "https://meet.example/q4")
      const nextColor = await page.evaluate(() => {
        const resolve = (v) => { const s = document.createElement("span"); s.style.color = `var(${v})`; document.body.appendChild(s); const c = getComputedStyle(s).color; s.remove(); return c }
        const row = document.querySelector('[data-cal-next="ev_yf"] > div')
        return { actual: getComputedStyle(row).color, blue: resolve("--blue") }
      })
      assert.equal(nextColor.actual, nextColor.blue, `${theme}: NextCard countdown uses --blue`)
      assert.deepEqual(await ids(page, "[data-cal-due] [data-todo]", "data-todo"), ["td_1", "td_2"], "overdue and due today")
      assert.match(await page.locator("[data-cal-fresh]").innerText(), /数据截至 3 小时前/)
      assert.equal(await page.locator("[data-cal-fresh-failed]").innerText(), "1 本日历同步失败")
      assert.equal(await page.locator("[data-cal-zone]").count(), 0, "the browser is in the reader's zone")
      assert.ok(m.calls.some((c) => c.method === "POST" && c.path === "/api/calendar/sources/conn_ics/sync"), "opening the page asks the sources for changes")
      await shot(page, `calendar-day-1440-${theme}`)

      /* an event beside the day */
      await page.locator('[data-cal-event="ev_yf"]').click()
      await page.waitForURL(/#\/calendar\/e\/ev_yf\?view=day$/)
      await page.locator('[data-cal-panel] [data-cal-detail="ev_yf"]').waitFor()
      const detailUntil = await page.evaluate(() => {
        const resolve = (v) => { const s = document.createElement("span"); s.style.color = `var(${v})`; document.body.appendChild(s); const c = getComputedStyle(s).color; s.remove(); return c }
        const span = document.querySelector('[data-cal-detail="ev_yf"] [data-cal-fact="when"] > div:last-child > span:last-child')
        return { actual: getComputedStyle(span).color, blue: resolve("--blue") }
      })
      assert.equal(detailUntil.actual, detailUntil.blue, `${theme}: Event detail countdown uses --blue`)
      assert.deepEqual(await ids(page, "[data-cal-person]", "data-cal-person"), ["Morgan", "周可", "许岚", "林舟"])
      assert.deepEqual(await ids(page, "[data-cal-rsvp]", "data-cal-rsvp"), ["accepted", "accepted", "tentative", "needs_action"])
      assert.equal(await page.locator("[data-cal-also]").innerText(), "也出现在：团队")
      assert.equal(await page.locator("[data-cal-detail-join]").getAttribute("href"), "https://meet.example/q4")
      assert.equal(await page.locator('[data-cal-person="周可"]').getAttribute("href"), "#/contacts/p_zhou")
      await shot(page, `calendar-event-1440-${theme}`)
      await page.locator("[data-cal-panel-close]").click()
      await page.waitForURL(/#\/calendar\?view=day$/)

      /* the week: the month, the sources by person, seven days with deadlines and a goal */
      await page.locator('[data-seg="week"]').click()
      await page.locator('[data-cal-view="week"][data-cal-ready="true"] [data-cal-grid="7"]').waitFor()
      const weekToday = await page.evaluate(() => {
        const resolve = (v) => { const s = document.createElement("span"); s.style.color = `var(${v})`; document.body.appendChild(s); const c = getComputedStyle(s).color; s.remove(); return c }
        const todayNum = document.querySelector('[data-cal-day-head="2026-11-18"] > span:last-child')
        const otherNum = document.querySelector('[data-cal-day-head="2026-11-19"] > span:last-child')
        return {
          todayBg: getComputedStyle(todayNum).backgroundColor,
          todayFg: getComputedStyle(todayNum).color,
          otherBg: getComputedStyle(otherNum).backgroundColor,
          primary: resolve("--primary"),
          onPrimary: resolve("--primary-foreground"),
        }
      })
      assert.equal(weekToday.todayBg, weekToday.primary, `${theme}: week header highlights today with primary pill`)
      assert.equal(weekToday.todayFg, weekToday.onPrimary, `${theme}: week header today pill uses primary-foreground`)
      assert.equal(weekToday.otherBg, "rgba(0, 0, 0, 0)", `${theme}: other days have no solid background pill`)
      assert.equal(await page.locator("[data-cal-label]").innerText(), "11月16日 – 11月22日")
      assert.deepEqual(await ids(page, "[data-cal-day-head]", "data-cal-day-head"), ["2026-11-16", "2026-11-17", "2026-11-18", "2026-11-19", "2026-11-20", "2026-11-21", "2026-11-22"])
      assert.equal(await page.locator('[data-cal-allday="ev_freeze"]').count(), 1, "multi-day all-day event renders as a single spanning bar")
      assert.equal(await page.locator('[data-cal-allday="ev_freeze"]').getAttribute("data-cal-span"), "3", "multi-day bar spans Mon–Wed (3 columns)")
      assert.equal(await page.locator('[data-cal-allday-cell="2026-11-20"] [data-cal-mark="goal"]').count(), 1)
      assert.equal(await page.locator('[data-cal-allday-cell="2026-11-16"] [data-cal-mark="todo"]').getAttribute("class").then((c) => c.includes("text-destructive")), true, "overdue in red")
      assert.equal(await page.locator('[data-cal-source-state="error"]').innerText(), "同步失败")
      assert.equal(await page.locator('[data-cal-sources-subscribed] [data-cal-source="cal_allhands"] [data-cal-source-toggle]').count(), 1, "subscribed calendars sit under Subscribed with toggles")
      assert.equal(await page.locator('[data-cal-event="ev_ah"]').count(), 1, "subscribed events render by default")
      assert.equal(await page.locator('[data-cal-event="ev_ah"]').getAttribute("data-cal-invite"), null, "subscribed events are not marked as personal invites awaiting reply")
      assert.equal(await page.locator('[data-cal-source="cal_chen"] [data-cal-source-toggle]').count(), 0, "a contact's calendar gives free/busy only and is not drawn")
      assert.equal(await page.locator('[data-cal-month-day="2026-11-18"]').getAttribute("aria-current"), "date")
      assert.equal(await page.locator('[data-cal-sources-unassigned] [data-cal-source="cal_fb_unassigned"]').count(), 1, "an unassigned free/busy-only calendar stays apart")
      await shot(page, `calendar-week-1440-${theme}`)
      /* hiding a subscribed calendar hides its events and persists in localStorage */
      await page.locator('[data-cal-source-toggle="cal_allhands"]').click()
      await page.waitForFunction(() => !document.querySelector('[data-cal-event="ev_ah"]'))
      assert.deepEqual(await page.evaluate(() => JSON.parse(localStorage.getItem("steve-cal-hidden"))), ["cal_allhands"])
      await page.locator('[data-cal-source-toggle="cal_allhands"]').click()
      await page.locator('[data-cal-event="ev_ah"]').waitFor()
      /* collapsing a sidebar group persists in localStorage */
      await page.locator('[data-cal-group-trigger="subscribed"]').click()
      assert.deepEqual(await page.evaluate(() => JSON.parse(localStorage.getItem("steve-cal-rail-groups"))), { managed: true, subscribed: false })
      await page.locator('[data-cal-group-trigger="subscribed"]').click()
      assert.deepEqual(await page.evaluate(() => JSON.parse(localStorage.getItem("steve-cal-rail-groups"))), { managed: true, subscribed: true })
      /* changing a subscribed calendar's color calls PATCH with hex and updates */
      await page.locator('[data-cal-color-trigger="cal_allhands"]').click({ force: true })
      await Promise.all([
        page.waitForResponse((r) => new URL(r.url()).pathname === "/api/calendar/calendars/cal_allhands" && r.request().method() === "PATCH" && r.status() === 200),
        page.locator('[data-cal-color-popover="cal_allhands"] [data-cal-color-opt="#8b5cf6"]').click(),
      ])
      assert.ok(m.calls.some((c) => c.method === "PATCH" && c.path === "/api/calendar/calendars/cal_allhands" && c.body?.color === "#8b5cf6"), "color picker persists custom hex via PATCH")
      /* hiding a managed calendar hides its events, and stays hidden */
      const homes = await page.locator('[data-cal-event]').filter({ hasText: "羽毛球" }).count()
      assert.equal(homes, 1)
      await page.locator('[data-cal-source-toggle="cal_home"]').click()
      await page.waitForFunction(() => ![...document.querySelectorAll("[data-cal-event]")].some((x) => x.textContent.includes("羽毛球")))
      assert.deepEqual(await page.evaluate(() => JSON.parse(localStorage.getItem("steve-cal-hidden"))), ["cal_home"])
      await page.locator('[data-cal-source-toggle="cal_home"]').click()
      /* a day head opens that day */
      await page.locator('[data-cal-day-head="2026-11-19"]').click()
      await page.waitForURL(/#\/calendar\?view=day&d=2026-11-19$/)
      await page.locator('[data-cal-view="day"][data-cal-ready="true"] [data-cal-summary="2026-11-19"]').waitFor()
      assert.equal(await page.locator("[data-cal-next]").count(), 0, "another day has no next meeting")

      /* the month: five/six weeks, spanning multi-day bar, compact timed rows, overflow popover & day drilldown */
      await page.locator('[data-seg="month"]').click()
      await page.locator('[data-cal-view="month"][data-cal-ready="true"] [data-cal-month-grid="2026-11"]').waitFor()
      assert.equal(await page.locator("[data-cal-label]").innerText(), "2026年11月")
      assert.equal(await page.locator('[data-cal-month-grid="2026-11"] [data-cal-allday="ev_freeze"]').count(), 1, "month view draws multi-day bar as one span")
      assert.equal(await page.locator('[data-cal-month-grid="2026-11"] [data-cal-allday="ev_freeze"]').getAttribute("data-cal-span"), "3")
      assert.equal(await page.locator('[data-cal-month-more="2026-11-18"]').count(), 1, "busy Wednesday overflows into +N more")
      await page.locator('[data-cal-month-more="2026-11-18"]').click()
      await page.locator('[data-cal-month-popover="2026-11-18"]').waitFor()
      await page.keyboard.press("Escape")
      await shot(page, `calendar-month-1440-${theme}`)
      /* clicking "Open day" inside the overflow popover drills down to day view */
      await page.locator('[data-cal-month-more="2026-11-18"]').click()
      await page.locator('[data-cal-month-popover-day="2026-11-18"]').click()
      await page.waitForURL(/#\/calendar\?view=day$/)
      await page.locator('[data-cal-view="day"][data-cal-ready="true"] [data-cal-event="ev_yf"]').waitFor()

      /* the agenda */
      await page.goto(base + "/#/calendar?view=agenda")
      await page.locator('[data-cal-view="agenda"][data-cal-ready="true"] [data-cal-agenda]').waitFor()
      const agendaToday = await page.evaluate(() => {
        const resolve = (v) => { const s = document.createElement("span"); s.style.color = `var(${v})`; document.body.appendChild(s); const c = getComputedStyle(s).color; s.remove(); return c }
        const badge = document.querySelector('[data-cal-agenda-day="2026-11-18"] > a > span')
        return {
          bg: badge ? getComputedStyle(badge).backgroundColor : null,
          fg: badge ? getComputedStyle(badge).color : null,
          primary: resolve("--primary"),
          onPrimary: resolve("--primary-foreground"),
        }
      })
      assert.equal(agendaToday.bg, agendaToday.primary, `${theme}: agenda today pill uses primary background`)
      assert.equal(agendaToday.fg, agendaToday.onPrimary, `${theme}: agenda today pill uses primary-foreground`)
      assert.equal(await page.locator("[data-cal-label]").innerText(), "11月18日 – 12月1日")
      assert.deepEqual((await ids(page, "[data-cal-agenda-day]", "data-cal-agenda-day")).slice(0, 4), ["2026-11-18", "2026-11-19", "2026-11-20", "2026-11-21"])
      await shot(page, `calendar-agenda-1440-${theme}`)
      await page.close()
    }
    {
      /* a phone: the agenda first, under a week strip; an event is its own page; 3 日 for conflicts */
      const { page } = await open({ theme, width: 390 })
      await page.locator('[data-cal-view="agenda"][data-cal-ready="true"] [data-cal-strip]').waitFor()
      assert.deepEqual(await ids(page, "[data-mobile-tabs] a", "data-tab"), ["chat", "inbox", "items", "calendar", "todos"])
      assert.equal(await page.locator('[data-tab="calendar"]').getAttribute("aria-current"), "page")
      assert.deepEqual(await ids(page, "[data-cal-toolbar] [data-seg]", "data-seg"), ["agenda", "day", "three"])
      await page.locator('[data-cal-next="ev_yf"]').waitFor()
      await shot(page, `calendar-agenda-390-${theme}`)
      /* opening an event from a scrolled agenda resets the detail page's scroll position and sticky bar state */
      await page.evaluate(() => {
        const scroller = document.querySelector("[data-page-bar] + div")
        scroller.scrollTop = 320
        scroller.dispatchEvent(new Event("scroll"))
      })
      await page.locator('[data-cal-agenda-event="ev_hub"]').click()
      await page.locator('[data-cal-detail="ev_hub"]').waitFor()
      assert.equal(await page.locator("[data-cal-panel]").count(), 0)
      const detailScroll = await page.evaluate(() => ({
        top: document.querySelector("[data-page-bar] + div").scrollTop,
        quiet: document.querySelector("[data-page-bar] [data-quiet]") !== null,
      }))
      assert.equal(detailScroll.top, 0, "phone event detail starts at top instead of inheriting agenda scrollTop")
      assert.equal(detailScroll.quiet, true, "phone event detail resets sticky header scrolled state")
      await shot(page, `calendar-event-390-${theme}`)
      await page.locator("[data-back]").first().click()
      await page.locator("[data-cal-agenda]").waitFor()
      await page.locator('[data-seg="three"]').click()
      await page.locator('[data-cal-view="three"][data-cal-ready="true"] [data-cal-grid="3"]').waitFor()
      await shot(page, `calendar-three-390-${theme}`)
      await page.locator('[data-seg="day"]').click()
      await page.locator('[data-cal-view="day"][data-cal-ready="true"] [data-cal-grid="1"]').waitFor()
      await shot(page, `calendar-day-390-${theme}`)
      /* week and month links become 3 日 on a phone */
      await page.goto(base + "/#/calendar?view=week")
      await page.locator('[data-cal-view="three"][data-cal-ready="true"] [data-cal-grid="3"]').waitFor()
      await page.goto(base + "/#/calendar?view=month")
      await page.locator('[data-cal-view="three"][data-cal-ready="true"] [data-cal-grid="3"]').waitFor()
      await page.close()
    }
  }

  /* the browser in another zone: the page still shows the reader's times, and says which zone */
  {
    const { page } = await open({ zone: "America/New_York" })
    await page.locator('[data-cal-event="ev_yf"]').waitFor()
    assert.equal(await page.locator("[data-cal-zone]").innerText(), "按 Asia/Shanghai 显示")
    await page.close()
  }
  /* a browser zone with the same clock (Asia/Taipei) needs no note */
  {
    const { page } = await open({ zone: "Asia/Taipei" })
    await page.locator('[data-cal-event="ev_yf"]').waitFor()
    assert.equal(await page.locator("[data-cal-zone]").count(), 0)
    assert.equal(await page.locator("[data-nav-next]").innerText(), "10:30")
    assert.equal(await page.locator("[data-cal-label]").innerText(), "11月18日 周三")
    await page.close()
  }

  /* rapid desktop event switching: a slow earlier detail response never overwrites the newly selected event */
  {
    const { page } = await open({ delayDetailFor: "ev_yf" })
    await page.locator('[data-cal-view="day"][data-cal-ready="true"] [data-cal-event="ev_yf"]').waitFor()
    await page.locator('[data-cal-event="ev_yf"]').click()
    await page.waitForURL(/#\/calendar\/e\/ev_yf\?view=day$/)
    await page.locator('[data-cal-event="ev_hub"]').click()
    await page.locator('[data-cal-panel] [data-cal-detail="ev_hub"]').waitFor()
    await new Promise((r) => setTimeout(r, 250))
    assert.equal(await page.locator('[data-cal-panel] [data-cal-detail="ev_hub"]').count(), 1, "newer event detail stays visible after stale response arrives")
    assert.equal(await page.locator('[data-cal-panel] [data-cal-detail="ev_yf"]').count(), 0)
    await page.close()
  }

  /* DST regression: GMT badge follows the viewed range's season, not today's clock */
  {
    const { page } = await open({ zone: "America/New_York", rangeTz: "America/New_York", hash: "/#/calendar?view=day&d=2026-07-15" })
    await page.locator('[data-cal-view="day"][data-cal-ready="true"] [data-cal-day-head="2026-07-15"]').waitFor()
    assert.equal(await page.locator("[data-cal-tz-badge]").innerText(), "GMT-4", "summer date shows EDT GMT-4 even when today is November")
    await page.goto(base + "/#/calendar?view=day&d=2026-11-18")
    await page.locator('[data-cal-view="day"][data-cal-ready="true"] [data-cal-day-head="2026-11-18"]').waitFor()
    assert.equal(await page.locator("[data-cal-tz-badge]").innerText(), "GMT-5", "November date shows EST GMT-5")
    await page.close()
  }

  /* Async navigation regression: paging into a day with an early (<08:00) event scrolls up once its fresh agenda arrives */
  {
    const dawn = ev(19, 5, 30, 6, 15, "早班航班", { id: "ev_dawn" })
    const { page, eventsRequested, releaseEvents } = await open({ hash: "/#/calendar?view=day", extraEvents: [dawn], holdEventsFor: "2026-11-19" })
    try {
      await page.locator('[data-cal-view="day"][data-cal-ready="true"] [data-cal-event="ev_yf"]').waitFor()
      const initialTop = await page.locator("[data-cal-scroll]").evaluate((el) => el.scrollTop)
      assert.ok(initialTop >= 360, `regular day opens near 07:30 (got ${initialTop})`)
      await page.locator('[data-cal-step="next"]').click()
      await eventsRequested
      await page.locator('[data-cal-view="day"][data-cal-ready="false"][aria-busy="true"]').waitFor()
      releaseEvents()
      await page.locator('[data-cal-view="day"][data-cal-ready="true"] [data-cal-event="ev_dawn"]').waitFor()
      const dawnTop = await page.locator("[data-cal-scroll]").evaluate((el) => el.scrollTop)
      assert.ok(dawnTop <= 250, `navigating to 05:30 event pulls scrollTop up to ~04:30 once loaded (got ${dawnTop})`)
      /* manual scroll is not hijacked when selecting an event on the same day */
      await page.locator("[data-cal-scroll]").evaluate((el) => { el.scrollTop = 500 })
      await page.locator('[data-cal-event]').filter({ hasText: "季度预算" }).click()
      await page.locator("[data-cal-panel]").waitFor()
      const afterSelectTop = await page.locator("[data-cal-scroll]").evaluate((el) => el.scrollTop)
      assert.equal(afterSelectTop, 500, "selecting an event preserves the user's manual scroll position")
    } finally {
      releaseEvents()
      await page.close()
    }
  }

  /* Held month switch & cross-month multi-day bar: stale day agenda never satisfies month readiness */
  {
    const crossMonth = { ...ev(28, 0, 0, 0, 0, "跨月演练", { id: "ev_cross_month", cal: "cal_holidays" }), all_day: true, start: "2026-11-28", end: "2026-12-02" }
    const { page, eventsRequested, releaseEvents } = await open({ hash: "/#/calendar?view=day&d=2026-11-19", extraEvents: [crossMonth], holdEventsFor: "2026-10-26" })
    try {
      await page.locator('[data-cal-view="day"][data-cal-ready="true"] [data-cal-summary="2026-11-19"]').waitFor()
      await page.locator('[data-seg="month"]').click()
      await eventsRequested
      await page.locator('[data-cal-view="month"][data-cal-ready="false"][aria-busy="true"]').waitFor()
      releaseEvents()
      await page.locator('[data-cal-view="month"][data-cal-ready="true"] [data-cal-month-grid="2026-11"]').waitFor()
      assert.equal(await page.locator('[data-cal-month-grid="2026-11"] [data-cal-allday="ev_freeze"]').count(), 1)
      assert.equal(await page.locator('[data-cal-month-grid="2026-11"] [data-cal-allday="ev_freeze"]').getAttribute("data-cal-span"), "3")
      assert.equal(await page.locator('[data-cal-month-week="2026-11-23"] [data-cal-allday="ev_cross_month"]').count(), 1)
      assert.equal(await page.locator('[data-cal-month-week="2026-11-23"] [data-cal-allday="ev_cross_month"]').getAttribute("data-cal-span"), "2")
      assert.equal(await page.locator('[data-cal-month-week="2026-11-30"] [data-cal-allday="ev_cross_month"]').count(), 1)
      assert.equal(await page.locator('[data-cal-month-week="2026-11-30"] [data-cal-allday="ev_cross_month"]').getAttribute("data-cal-span"), "3")
    } finally {
      releaseEvents()
      await page.close()
    }
  }

  /* View-switch failure keeps stale agenda with data-cal-ready="false" and clears aria-busy once loading ends */
  {
    const { page, eventsRequested, releaseEvents } = await open({
      hash: "/#/calendar?view=day&d=2026-11-19",
      holdEventsFor: "2026-10-26",
      failEventsFor: "2026-10-26",
    })
    try {
      await page.locator('[data-cal-view="day"][data-cal-ready="true"] [data-cal-summary="2026-11-19"]').waitFor()
      await page.locator('[data-seg="month"]').click()
      await eventsRequested
      await page.locator('[data-cal-view="month"][data-cal-ready="false"][aria-busy="true"]').waitFor()
      const failed = page.waitForResponse((r) => new URL(r.url()).pathname === "/api/calendar/events" && r.status() === 500)
      releaseEvents()
      await failed
      await page.locator('[data-cal-view="month"][data-cal-ready="false"]:not([aria-busy])').waitFor()
    } finally {
      releaseEvents()
      await page.close()
    }
  }

  /* no calendar yet, and a Hub without calendars */
  for (const width of [1440, 390]) {
    const { page } = await open({ mode: "none", width })
    await page.locator("[data-calendar-prompt]").waitFor()
    assert.equal(await page.locator("[data-calendar-deadlines] [data-todo]").count(), 3)
    assert.equal(await page.locator("[data-nav-next]").count(), 0)
    await shot(page, `calendar-none-${width}-light`)
    await page.locator("[data-calendar-connect]").click()
    await page.waitForFunction(() => location.hash === "#/settings/connections/ics")
    await page.close()
  }
  {
    const { page, m } = await open({ mode: "fail" })
    const error = page.locator("[data-cal-error]")
    await error.waitFor()
    assert.equal(await page.locator("[data-calendar-connect]").count(), 0)
    const sourceReads = () => m.calls.filter(({ path }) => path === "/api/calendar/sources").length
    const before = sourceReads()
    const response = page.waitForResponse((r) => new URL(r.url()).pathname === "/api/calendar/sources" && r.status() === 404)
    await error.getByRole("button").click()
    await response
    await error.waitFor()
    assert.equal(sourceReads(), before + 1)
    await page.close()
  }

  /* English */
  {
    const { page } = await open({ lang: "en", hash: "/#/calendar?view=week" })
    await page.locator('[data-cal-view="week"][data-cal-ready="true"] [data-cal-grid="7"]').waitFor()
    assert.equal(await page.locator("[data-cal-label]").innerText(), "Nov 16 – Nov 22")
    assert.equal(await page.locator('[data-cal-source-state="error"]').innerText(), "Sync failed")
    await page.goto(base + "/#/calendar?view=day")
    await page.locator('[data-cal-view="day"][data-cal-ready="true"] [data-cal-sum-head]').waitFor()
    assert.equal(await page.locator("[data-cal-sum-head]").innerText(), "7 meetings, 1 conflict, 1 invitation to answer, 1 todo due, 1 overdue.")
    await page.close()
  }

  /* Paused 19-calendar connection: keeps calendars & events visible read-only with paused banner + last sync time, skips /sync */
  {
    const { page, m } = await open({ theme: "light", width: 1280, hash: "/#/calendar?view=week", mode: "paused19" })
    await page.locator('[data-cal-view="week"][data-cal-ready="true"] [data-cal-grid="7"]').waitFor()
    assert.equal(await page.locator('[data-calendar="connected"]').count(), 1)
    assert.equal(await page.locator("[data-calendar-prompt]").count(), 0)
    const banner = page.locator("[data-cal-paused-banner]")
    await banner.waitFor()
    assert.equal(await banner.getAttribute("data-cal-paused-scope"), "all")
    assert.match(await banner.innerText(), /已暂停/)
    assert.match(await banner.innerText(), /09:52/)
    assert.equal(await page.locator("[data-cal-paused-action]").getAttribute("href"), "#/settings/connections/connections/con_plugin_cal?focus=calendar")
    assert.equal(await page.locator("[data-cal-fresh-paused]").innerText(), "已暂停 · 只读")
    assert.equal(await page.locator("[data-cal-source]").count(), 19)
    assert.equal(await page.locator('[data-cal-source][data-cal-source-paused="true"][data-cal-source-readonly="true"]').count(), 19)
    assert.equal(await page.locator('[data-cal-source-state="paused"]').count(), 19)
    assert.ok((await page.locator("[data-cal-event]").count()) > 0, "current-week events remain visible while paused")
    assert.equal(await page.locator("[data-cal-color-trigger]").count(), 0, "color picker hidden when paused")
    assert.equal(m.calls.filter((c) => c.method === "POST" && c.path.includes("/sync")).length, 0, "opening paused calendar must not call /sync")
    /* local show/hide checkbox continues to filter cached events cleanly without backend requests */
    const workCount = await page.locator('[data-cal-event]').filter({ hasText: "暂停缓存日程 1" }).count()
    assert.ok(workCount > 0)
    await page.locator('[data-cal-source-toggle="cal_p_work"]').click()
    await page.waitForFunction(() => ![...document.querySelectorAll('[data-cal-event]')].some((el) => el.dataset.calEvent === "ev_p_0"))
    await page.locator('[data-cal-source-toggle="cal_p_work"]').click()
    await page.locator('[data-cal-event="ev_p_0"]').waitFor()
    assert.equal(m.calls.filter((c) => c.method === "PATCH").length, 0)
    await shot(page, "calendar-paused-19-week-1280-light")
    await page.locator('[data-seg="day"]').click()
    await page.locator('[data-cal-view="day"][data-cal-ready="true"] [data-cal-grid="1"]').waitFor()
    await shot(page, "calendar-paused-19-day-1280-light")
    await page.close()
  }
  {
    const { page, m } = await open({ theme: "dark", width: 390, mode: "paused19" })
    await page.locator('[data-cal-view="agenda"][data-cal-ready="true"] [data-cal-agenda]').waitFor()
    assert.equal(await page.locator('[data-calendar="connected"]').count(), 1)
    assert.equal(await page.locator("[data-calendar-prompt]").count(), 0)
    const banner = page.locator("[data-cal-paused-banner]")
    await banner.waitFor()
    assert.match(await banner.innerText(), /已暂停/)
    assert.match(await banner.innerText(), /09:52/)
    assert.ok((await page.locator("[data-cal-agenda-event]").count()) >= 24, "all 24 week events remain visible in agenda")
    assert.equal(m.calls.filter((c) => c.method === "POST" && c.path.includes("/sync")).length, 0, "phone paused calendar must not call /sync")
    await shot(page, "calendar-paused-19-agenda-390-dark")
    await page.locator('[data-cal-agenda-event="ev_p_0"]').click()
    await page.locator('[data-cal-detail="ev_p_0"]').waitFor()
    assert.match(await page.locator("[data-cal-detail-paused]").innerText(), /连接已暂停/)
    await shot(page, "calendar-paused-19-event-390-dark")
    await page.close()
  }
  {
    const { page, m } = await open({ lang: "en", theme: "light", width: 1280, hash: "/#/calendar?view=week", mode: "paused19" })
    await page.locator('[data-cal-view="week"][data-cal-ready="true"] [data-cal-grid="7"]').waitFor()
    const banner = page.locator("[data-cal-paused-banner]")
    assert.match(await banner.innerText(), /Connection paused/)
    assert.match(await banner.innerText(), /09:52/)
    assert.equal(await page.locator('[data-cal-source-state="paused"]').first().innerText(), "Paused")
    assert.equal(m.calls.filter((c) => c.method === "POST" && c.path.includes("/sync")).length, 0)
    await page.close()
  }
  {
    const { page, m } = await open({ theme: "light", width: 1280, hash: "/#/calendar?view=week", mode: "partialPaused" })
    await page.locator('[data-cal-view="week"][data-cal-ready="true"] [data-cal-grid="7"]').waitFor()
    assert.equal(await page.locator("[data-cal-paused-banner]").getAttribute("data-cal-paused-scope"), "partial")
    assert.equal(await page.locator("[data-cal-fresh-failed]").count(), 0, "header failed count excludes paused error calendars")
    assert.ok(m.calls.some((c) => c.method === "POST" && c.path === "/api/calendar/sources/conn_ics/sync"), "active source still syncs on open")
    assert.equal(m.calls.some((c) => c.method === "POST" && c.path === "/api/calendar/sources/con_plugin_cal/sync"), false, "paused source skips sync on open")
    await page.close()
  }
  assert.deepEqual(errors, [])
  console.log("calendar.browser: ok")
} finally {
  await browser.close()
}
