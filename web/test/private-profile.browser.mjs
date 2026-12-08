// Vite-only fixture for #1208 Private Owner Profile (#/settings/profile):
// exercises deterministic fields, evidence popovers, line edit/confirm/delete, pending proposals,
// online-hours override/reset, TagInput owner-written lists, data-source switches, Refresh, and manual no-directory flow.
import assert from "node:assert/strict"
import { mkdirSync } from "node:fs"

const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright")
const browser = await chromium.launch({
  headless: true,
  ...(process.env.PLAYWRIGHT_EXECUTABLE ? { executablePath: process.env.PLAYWRIGHT_EXECUTABLE } : {}),
})
const base = process.env.STEVE_TEST_WEB || "http://127.0.0.1:5197"
const shots = process.env.STEVE_TEST_SHOTS
if (shots) mkdirSync(shots, { recursive: true })

const NOW = 1_765_100_000_000

function rebuildHeader(profile) {
  const parts = [`Owner: ${profile.name.value || "Owner"}`]
  if (profile.title.value) {
    const dept = profile.department.chain.at(-1)
    parts[0] += `, ${profile.title.value}${dept ? ` · ${dept}` : ""}`
  }
  if (profile.work_location.value?.city) parts[0] += `, ${profile.work_location.value.city}`
  parts[0] += `, ${profile.timezone.iana}, local time ${profile.timezone.local_time}`
  if (profile.online_hours.status !== "not_enough_data" && profile.online_hours.windows?.weekdays) {
    const w = profile.online_hours.windows.weekdays
    const fmt = (m) => `${String(Math.floor(m / 60)).padStart(2, "0")}:${String(m % 60).padStart(2, "0")}`
    parts.push(`usually online: weekdays ${fmt(w.start_minute)}–${fmt(w.end_minute)}`)
  }
  const text = parts.join("; ") + "."
  profile.prompt_header_preview = text
  profile.prompt_header_chars = text.length
}

function createDirectoryProfile() {
  const profile = {
    user_id: "usr_lin",
    has_directory_plugin: true,
    name: {
      value: "林舟",
      directory_value: "林舟",
      origin: "directory_sync",
      overridden: false,
      source_label: "Acme Platform 目录",
      updated_at: NOW - 86_400_000,
    },
    title: {
      value: "工程负责人",
      directory_value: "工程负责人",
      origin: "directory_sync",
      overridden: false,
      source_label: "Acme Platform 目录",
      updated_at: NOW - 86_400_000,
    },
    department: {
      chain: ["平台研发", "基础架构"],
      directory_chain: ["平台研发", "基础架构"],
      origin: "directory_sync",
      overridden: false,
      source_label: "Acme Platform 目录",
      updated_at: NOW - 86_400_000,
    },
    manager: {
      value: "陈敏",
      directory_value: "陈敏",
      origin: "directory_sync",
      overridden: false,
      source_label: "Acme Platform 目录",
      updated_at: NOW - 86_400_000,
    },
    work_location: {
      value: { city: "杭州", region: "浙江", country_code: "CN", site: "园区 A" },
      directory_value: { city: "杭州", region: "浙江", country_code: "CN", site: "园区 A" },
      origin: "directory_sync",
      overridden: false,
      directory_provides_location: true,
      source_label: "Acme Platform 目录",
      updated_at: NOW - 86_400_000,
    },
    timezone: { iana: "Asia/Shanghai", configured: true, local_time: "09:30" },
    online_hours: {
      status: "available",
      windows: {
        weekdays: { start_minute: 570, end_minute: 1170 },
        weekends: null,
        weekday_active_days: 18,
        weekend_active_days: 2,
        total_active_days: 20,
      },
      origin: "computed",
      overridden: false,
      sample_days: 20,
      min_active_days: 10,
      window_days: 28,
      computed_at: NOW - 3_600_000,
    },
    languages: {
      shares: [
        { code: "zh", share_pct: 70, message_count: 35 },
        { code: "en", share_pct: 30, message_count: 15 },
      ],
      origin: "computed",
      overridden: false,
      sample_days: 20,
      computed_at: NOW - 3_600_000,
    },
    who_i_am: [
      {
        id: "line_who_1",
        section: "overview",
        text: "负责 Acme Platform 平台稳定性与核心发布。",
        status: "provisional",
        origin_class: "llm_inferred",
        pinned: false,
        evidence_count: 2,
        last_evidence_at: NOW - 86_400_000,
        evidence: [
          {
            id: "ev_1",
            source_kind: "chat",
            source_ref: "chat:release-room",
            excerpt: "本周由我负责统一调度发布窗口与稳定性检查",
            observed_at: NOW - 86_400_000,
          },
        ],
        pending_proposals: [],
        recent_revisions: [
          {
            id: "rev_who_1",
            entry_id: "line_who_1",
            op: "add",
            status: "applied",
            actor: "synthesis",
            before_block: null,
            after_block: "负责 Acme Platform 平台稳定性与核心发布。",
            reason: "weekly refresh",
            created_at: NOW - 86_400_000,
          },
          {
            id: "rev_who_update",
            entry_id: "line_who_1",
            op: "update",
            status: "applied",
            actor: "synthesis",
            before_block: "旧文本",
            after_block: "负责 Acme Platform 平台稳定性与核心发布。",
            reason: "owner_edited_via_api",
            created_at: NOW - 43_200_000,
          },
        ],
        updated_at: NOW - 86_400_000,
      },
      {
        id: "line_who_2",
        section: "overview",
        text: "先看实测证据再排期。",
        status: "confirmed",
        origin_class: "owner_edited",
        pinned: true,
        evidence_count: 1,
        last_evidence_at: NOW - 172_800_000,
        evidence: [],
        pending_proposals: [
          {
            id: "prop_1",
            entry_id: "line_who_2",
            op: "propose",
            status: "proposed",
            actor: "synthesis",
            before_block: "先看实测证据再排期。",
            after_block: "先看真实环境实测证据与指标后再决定排期。",
            reason: "recent review notes",
            created_at: NOW - 7_200_000,
          },
        ],
        recent_revisions: [],
        updated_at: NOW - 172_800_000,
      },
    ],
    how_i_communicate: [
      {
        id: "line_comm_1",
        section: "preference",
        text: "回复先给结论，再列出验证结果。",
        status: "confirmed",
        origin_class: "llm_inferred",
        pinned: false,
        evidence_count: 1,
        last_evidence_at: NOW - 86_400_000,
        evidence: [],
        pending_proposals: [],
        recent_revisions: [],
        updated_at: NOW - 86_400_000,
      },
    ],
    rules: [
      {
        id: "line_rule_1",
        section: "rule",
        text: "非紧急事项在通常在线时段外不推消息。",
        status: "confirmed",
        origin_class: "owner_edited",
        pinned: true,
        evidence_count: 0,
        last_evidence_at: null,
        evidence: [],
        pending_proposals: [],
        recent_revisions: [],
        updated_at: NOW - 86_400_000,
      },
    ],
    can_edit_memory: true,
    current_focus: [
      { kind: "goal", id: "td_goal_1208", title: "交付私有画像界面", updated_at: NOW, target_date: "2026-12-10" },
    ],
    recent_results: {
      items: [
        {
          kind: "goal",
          id: "td_goal_done_1",
          title: "补齐私有画像契约",
          completed_at: NOW - 43_200_000,
          artifacts: [],
        },
        {
          kind: "item",
          id: "ST-1216",
          title: "仓库权限校验与闸门",
          completed_at: NOW - 86_400_000,
          artifacts: [{ id: "art_1", title: "验收报告", kind: "commit" }],
        },
      ],
      computed_at: NOW - 3_600_000,
      window_days: 28,
    },
    help_with: ["架构评审"],
    interests: ["山地徒步"],
    data_sources: [
      {
        kind: "channel_space",
        source_id: "chan_1",
        label: "Acme Platform 研发群",
        message_count: 42,
        excluded: false,
      },
    ],
    prompt_header_preview: null,
    prompt_header_chars: 0,
    prompt_header_max_chars: 300,
  }
  rebuildHeader(profile)
  return profile
}

function createManualProfile() {
  const profile = {
    user_id: "usr_manual",
    has_directory_plugin: false,
    name: { value: "林舟", directory_value: null, origin: null, overridden: false, source_label: null, updated_at: null },
    title: { value: null, directory_value: null, origin: null, overridden: false, source_label: null, updated_at: null },
    department: { chain: [], directory_chain: [], origin: null, overridden: false, source_label: null, updated_at: null },
    manager: { value: null, directory_value: null, origin: null, overridden: false, source_label: null, updated_at: null },
    work_location: {
      value: null,
      directory_value: null,
      origin: null,
      overridden: false,
      directory_provides_location: false,
      source_label: null,
      updated_at: null,
    },
    timezone: { iana: "UTC", configured: false, local_time: "12:00" },
    online_hours: {
      status: "not_enough_data",
      windows: null,
      origin: null,
      overridden: false,
      sample_days: 9,
      min_active_days: 10,
      window_days: 28,
      computed_at: null,
    },
    languages: { shares: [], origin: null, overridden: false, sample_days: 9, computed_at: null },
    who_i_am: [],
    how_i_communicate: [],
    rules: [],
    can_edit_memory: true,
    current_focus: [],
    recent_results: { items: [], computed_at: null, window_days: 28 },
    help_with: [],
    interests: [],
    data_sources: [],
    prompt_header_preview: null,
    prompt_header_chars: 0,
    prompt_header_max_chars: 300,
  }
  rebuildHeader(profile)
  return profile
}

function applyFieldPatch(profile, body) {
  if (body.name) {
    profile.name.overridden = !body.name.clear_override
    profile.name.value = body.name.clear_override ? profile.name.directory_value : body.name.value
    profile.name.origin = body.name.clear_override ? "directory_sync" : "owner_explicit"
  }
  if (body.title) {
    profile.title.overridden = !body.title.clear_override
    profile.title.value = body.title.clear_override ? profile.title.directory_value : body.title.value
    profile.title.origin = body.title.clear_override ? (profile.title.directory_value ? "directory_sync" : null) : "owner_explicit"
  }
  if (body.department) {
    profile.department.overridden = !body.department.clear_override
    profile.department.chain = body.department.clear_override ? [...profile.department.directory_chain] : body.department.chain
  }
  if (body.manager) {
    profile.manager.overridden = !body.manager.clear_override
    profile.manager.value = body.manager.clear_override ? profile.manager.directory_value : body.manager.value
  }
  if (body.work_location) {
    profile.work_location.overridden = !body.work_location.clear_override
    profile.work_location.value = body.work_location.clear_override
      ? profile.work_location.directory_value
      : body.work_location.value
    profile.work_location.origin = body.work_location.clear_override
      ? (profile.work_location.directory_value ? "directory_sync" : null)
      : "owner_explicit"
  }
  if (body.online_hours) {
    if (body.online_hours.clear_override) {
      profile.online_hours.overridden = false
      profile.online_hours.origin = "computed"
      profile.online_hours.status = "available"
      profile.online_hours.windows = {
        weekdays: { start_minute: 570, end_minute: 1170 },
        weekends: null,
        weekday_active_days: 18,
        weekend_active_days: 2,
        total_active_days: 20,
      }
    } else {
      profile.online_hours.overridden = true
      profile.online_hours.origin = "owner_explicit"
      profile.online_hours.status = "owner_override"
      profile.online_hours.windows = {
        weekdays: body.online_hours.weekdays,
        weekends: body.online_hours.weekends ?? null,
        weekday_active_days: 0,
        weekend_active_days: 0,
        total_active_days: 0,
      }
    }
  }
  if (body.languages) {
    if (body.languages.clear_override) {
      profile.languages.overridden = false
      profile.languages.origin = "computed"
    } else {
      profile.languages.overridden = true
      profile.languages.origin = "owner_explicit"
      profile.languages.shares = body.languages.shares ?? []
    }
  }
  if (Array.isArray(body.help_with)) profile.help_with = body.help_with
  if (Array.isArray(body.interests)) profile.interests = body.interests
  rebuildHeader(profile)
}

function allLineArrays(profile) {
  return [profile.who_i_am, profile.how_i_communicate, profile.rules]
}

async function mountMockProfile(page, state, calls) {
  await page.addInitScript(() => localStorage.setItem("steve-lang", "zh-CN"))
  await page.route((u) => u.pathname.startsWith("/api/"), async (route) => {
    const req = route.request()
    const u = new URL(req.url())
    const p = u.pathname
    const m = req.method()
    const body = req.postData() ? JSON.parse(req.postData()) : null
    calls.push({ method: m, path: p, body })
    const json = (v, status = 200) => route.fulfill({ status, contentType: "application/json", body: JSON.stringify(v) })

    if (p === "/api/me") return json({ user: { id: state.user_id, name: "林舟", login: "linzhou", email: "linzhou@example.com", role: "owner" } })
    if (p === "/api/contacts/me" || p === "/api/me/contact") {
      return json({
        id: "me1",
        name: "林舟",
        is_me: true,
        kind: "real",
        aliases: [],
        rels: ["me"],
        tags: [],
        org: null,
        avatar: null,
        note: "",
        status: "active",
        visibility: "private",
        profile: { checked: 1, next_check: null, source: null, fields: {} },
        jobs: [],
        attrs: [],
        teams: [],
        merges: [],
        reports_to: [],
      })
    }
    if (p === "/api/me/profile" && m === "GET") return json(state)
    if (p === "/api/me/profile/fields" && m === "PATCH") {
      applyFieldPatch(state, body)
      return json(state)
    }
    if (p === "/api/me/profile/lines" && m === "POST") {
      const target =
        body.section === "overview"
          ? state.who_i_am
          : body.section === "preference"
            ? state.how_i_communicate
            : state.rules
      target.push({
        id: `line_new_${target.length + 1}`,
        section: body.section,
        text: body.text,
        status: "confirmed",
        origin_class: "owner_explicit",
        pinned: true,
        evidence_count: 0,
        last_evidence_at: null,
        evidence: [],
        pending_proposals: [],
        recent_revisions: [],
        updated_at: NOW,
      })
      return json(state)
    }
    if (p.startsWith("/api/me/profile/lines/") && m === "PATCH") {
      const id = decodeURIComponent(p.split("/").at(-1))
      for (const arr of allLineArrays(state)) {
        const line = arr.find((item) => item.id === id)
        if (!line) continue
        if (typeof body.text === "string") {
          line.text = body.text
          line.origin_class = "owner_edited"
          line.pinned = true
          line.status = "confirmed"
        }
        if (typeof body.pinned === "boolean") line.pinned = body.pinned
        if (body.confirm === true) line.status = "confirmed"
      }
      return json(state)
    }
    if (p.startsWith("/api/me/profile/lines/") && m === "DELETE") {
      const id = decodeURIComponent(p.split("/").at(-1))
      state.who_i_am = state.who_i_am.filter((x) => x.id !== id)
      state.how_i_communicate = state.how_i_communicate.filter((x) => x.id !== id)
      state.rules = state.rules.filter((x) => x.id !== id)
      return json(state)
    }
    if (p.startsWith("/api/me/profile/proposals/") && (p.endsWith("/apply") || p.endsWith("/dismiss")) && m === "POST") {
      const parts = p.split("/")
      const revId = decodeURIComponent(parts.at(-2))
      const action = parts.at(-1)
      for (const arr of allLineArrays(state)) {
        for (const line of arr) {
          const prop = line.pending_proposals.find((x) => x.id === revId)
          if (!prop) continue
          if (action === "apply" && prop.after_block) line.text = prop.after_block
          line.pending_proposals = line.pending_proposals.filter((x) => x.id !== revId)
        }
      }
      return json(state)
    }
    if (p === "/api/me/profile/sources" && m === "PUT") {
      for (const src of state.data_sources) {
        if (src.kind === body.kind && src.source_id === body.source_id) src.excluded = body.excluded
      }
      return json(state)
    }
    if (p === "/api/me/profile/refresh" && m === "POST") {
      rebuildHeader(state)
      return json({ profile: state, facts_updated: 1, synthesis_status: "unchanged" })
    }
    return json({ error: "fixture" }, 404)
  })
}

try {
  // Scenario A: Rich directory-backed profile (Desktop 1440 light)
  {
    const state = createDirectoryProfile()
    const calls = []
    const errors = []
    const page = await browser.newPage({ locale: "zh-CN", viewport: { width: 1440, height: 900 }, reducedMotion: "reduce", colorScheme: "light" })
    page.on("pageerror", (e) => errors.push(e.message))
    page.on("console", (msg) => {
      if (msg.type() === "error") errors.push(msg.text())
    })
    await mountMockProfile(page, state, calls)
    await page.goto(`${base}/test/fixtures/settings-panes.html#/profile`)
    await page.locator("[data-profile-settings]").waitFor()
    await page.locator("[data-profile-overview-card]").waitFor()

    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= document.documentElement.clientWidth), true, "no overflow at 1440 light")

    // Class distinctions & provisional state
    assert.equal(await page.locator('[data-profile-line-class="synthesized"]').count(), 2)
    assert.equal(await page.locator('[data-profile-line-class="owner_edited"]').count(), 2)
    assert.equal(await page.locator('[data-profile-line="line_who_1"][data-profile-line-provisional="true"]').count(), 1)
    assert.match(await page.locator("[data-profile-header-text]").innerText(), /工程负责人/)

    // Evidence popovers open in top layer and close on Escape
    await page.locator('[data-profile-evidence="fact:title"]').click()
    await page.locator('[data-profile-evidence-popover="fact:title"]').waitFor()
    assert.match(await page.locator('[data-profile-evidence-popover="fact:title"]').innerText(), /Acme Platform 目录/)
    await page.keyboard.press("Escape")
    await page.locator('[data-profile-evidence-popover="fact:title"]').waitFor({ state: "hidden" })

    await page.locator('[data-profile-evidence="line:line_who_1"]').click()
    await page.locator('[data-profile-evidence-popover="line:line_who_1"]').waitFor()
    const linePopoverText = await page.locator('[data-profile-evidence-popover="line:line_who_1"]').innerText()
    assert.match(linePopoverText, /每周|weekly refresh/)
    assert.match(linePopoverText, /调度发布窗口与稳定性检查/)
    // Revert button only shows for `op === "add"`, never for `op === "update"`.
    assert.equal(await page.locator('[data-profile-revert="rev_who_1"]').count(), 1)
    assert.equal(await page.locator('[data-profile-revert="rev_who_update"]').count(), 0)
    await page.keyboard.press("Escape")

    // Confirm provisional line -> no longer provisional
    await page.locator('[data-profile-line-confirm="line_who_1"]').click()
    await page.locator('[data-profile-line="line_who_1"]:not([data-profile-line-provisional])').waitFor()

    // Edit synthesized line -> becomes owner_edited
    await page.locator('[data-profile-line-edit="line_comm_1"]').click()
    await page.locator('[data-profile-line-input="line_comm_1"]').fill("回复保持简洁，先给结论。")
    await page.locator('[data-profile-line-save="line_comm_1"]').click()
    await page.locator('[data-profile-line="line_comm_1"][data-profile-line-class="owner_edited"]').waitFor()
    assert.equal(await page.locator('[data-profile-line-text="line_comm_1"]').innerText(), "回复保持简洁，先给结论。")

    // Apply pending proposal -> proposal card removed & text updated
    await page.locator('[data-profile-proposal-apply="prop_1"]').click()
    await page.locator('[data-profile-proposal="prop_1"]').waitFor({ state: "detached" })
    assert.match(await page.locator('[data-profile-line-text="line_who_2"]').innerText(), /实测证据与指标/)

    // Delete a line -> removed from DOM
    await page.locator('[data-profile-line-delete="line_rule_1"]').click()
    await page.locator('[data-profile-line="line_rule_1"]').waitFor({ state: "detached" })

    // Add a new rule line -> classified as owner_written (OriginClass::OwnerExplicit)
    await page.locator('[data-profile-line-add="rule"]').click()
    await page.locator('[data-profile-line-add-input="rule"]').fill("长任务先给步骤清单再执行。")
    await page.locator('[data-profile-line-add-save="rule"]').click()
    await page.locator('[data-profile-section="rule"] [data-profile-line-class="owner_written"]').waitFor()
    assert.match(await page.locator('[data-profile-section="rule"] [data-profile-line-class="owner_written"]').innerText(), /自己写的/)

    // Override online hours and reset back to automatic
    await page.locator('[data-profile-fact-edit="online_hours"]').click()
    await page.locator('[data-profile-oh-wd-start]').fill("10:00")
    await page.locator('[data-profile-oh-wd-end]').fill("18:30")
    await page.locator('[data-profile-oh-save]').click()
    await page.locator('[data-profile-fact="online_hours"][data-profile-overridden="true"]').waitFor()
    assert.match(await page.locator('[data-profile-fact-value="online_hours"]').innerText(), /10:00–18:30/)

    await page.locator('[data-profile-fact-reset="online_hours"]').click()
    await page.locator('[data-profile-fact="online_hours"]:not([data-profile-overridden])').waitFor()
    assert.match(await page.locator('[data-profile-fact-value="online_hours"]').innerText(), /09:30–19:30/)

    // Add an owner-written help_with tag via TagInput
    const helpInput = page.locator('[data-profile-owner-field="help_with"] input.ui-tagc__input')
    await helpInput.fill("性能调优")
    await helpInput.press("Enter")
    await page.waitForFunction(() => document.querySelector('[data-profile-owner-field="help_with"]')?.textContent?.includes("性能调优"))

    // Toggle data source exclusion switch
    await page.locator('[data-profile-source-switch="channel_space:chan_1"]').click()
    assert.equal(calls.some((c) => c.path === "/api/me/profile/sources" && c.body?.excluded === true), true)

    // Explicit Update now button
    await page.locator('[data-profile-refresh-btn]').click()
    assert.equal(calls.some((c) => c.method === "POST" && c.path === "/api/me/profile/refresh"), true)

    // Focus & recent result links route goals to #/todos/:id and items to #/items/:id
    await page.locator('[data-profile-focus-link="td_goal_1208"]').click()
    assert.equal(await page.evaluate(() => location.hash), "#/todos/td_goal_1208")
    await page.evaluate(() => {
      location.hash = "#/profile"
    })
    await page.locator("[data-profile-overview-card]").waitFor()
    await page.locator('[data-profile-result-link="td_goal_done_1"]').click()
    assert.equal(await page.evaluate(() => location.hash), "#/todos/td_goal_done_1")
    await page.evaluate(() => {
      location.hash = "#/profile"
    })
    await page.locator("[data-profile-overview-card]").waitFor()
    await page.locator('[data-profile-result-link="ST-1216"]').click()
    assert.equal(await page.evaluate(() => location.hash), "#/items/ST-1216")
    await page.evaluate(() => {
      location.hash = "#/profile"
    })
    await page.locator("[data-profile-overview-card]").waitFor()

    if (shots) await page.screenshot({ path: `${shots}/private-profile-1440-light.png`, fullPage: true })
    assert.deepEqual(errors, [], `Scenario A errors: ${errors.join("; ")}`)
    await page.close()
  }

  // Scenario B: No directory plugin + not_enough_data (Mobile 390 dark)
  {
    const state = createManualProfile()
    const calls = []
    const errors = []
    const page = await browser.newPage({ locale: "zh-CN", viewport: { width: 390, height: 844 }, reducedMotion: "reduce", colorScheme: "dark" })
    page.on("pageerror", (e) => errors.push(e.message))
    page.on("console", (msg) => {
      if (msg.type() === "error") errors.push(msg.text())
    })
    await mountMockProfile(page, state, calls)
    await page.goto(`${base}/test/fixtures/settings-panes.html?theme=dark#/profile`)
    await page.locator("[data-profile-settings]").waitFor()
    await page.locator("[data-profile-no-directory-notice]").waitFor()
    await page.locator("[data-profile-online-hours-empty]").waitFor()

    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= document.documentElement.clientWidth), true, "no overflow at 390 dark")
    assert.match(await page.locator("[data-profile-online-hours-empty]").innerText(), /数据不足/)

    // Fill Title manually without directory plugin -> prompt header updates
    await page.locator('[data-profile-fact-edit="title"]').click()
    await page.locator('[data-profile-fact-input="title"]').fill("系统工程师")
    await page.locator('[data-profile-fact-save="title"]').click()
    await page.waitForFunction(() => document.querySelector('[data-profile-header-text]')?.textContent?.includes("系统工程师"))

    // Fill Work location manually -> prompt header updates with city
    await page.locator('[data-profile-fact-edit="work_location"]').click()
    await page.locator('[data-profile-loc-city]').fill("上海")
    await page.locator('[data-profile-fact-save="work_location"]').click()
    await page.waitForFunction(() => document.querySelector('[data-profile-header-text]')?.textContent?.includes("上海"))

    // Evidence popover stays inside 390px viewport
    await page.locator('[data-profile-evidence="fact:work_location"]').click()
    const pop = page.locator('[data-profile-evidence-popover="fact:work_location"]')
    await pop.waitFor()
    const box = await pop.boundingBox()
    assert.ok(box && box.x >= 0 && box.x + box.width <= 390, `mobile popover clipped: ${JSON.stringify(box)}`)
    await page.keyboard.press("Escape")

    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= document.documentElement.clientWidth), true, "still no overflow after edits at 390 dark")
    if (shots) await page.screenshot({ path: `${shots}/private-profile-390-dark.png`, fullPage: true })
    assert.deepEqual(errors, [], `Scenario B errors: ${errors.join("; ")}`)
    await page.close()
  }

  console.log("private-profile browser smoke: ok")
} finally {
  await browser.close()
}
