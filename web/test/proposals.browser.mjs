// Browser smoke for Proposal Pool (#/proposals, drawer, audit, cleanup, #/settings/proposals 2-mode cap, and Scene 5 parent synthesis view).
import assert from "node:assert/strict"
import { createServer } from "node:http"
import { pageResponse, patchFrame, snapshotViews, viewsResponse, itemView } from "./fixtures/wire-views.ts"
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright")
const browser = await chromium.launch({ headless: true, ...(process.env.PLAYWRIGHT_EXECUTABLE ? { executablePath: process.env.PLAYWRIGHT_EXECUTABLE } : {}) })
const base = process.env.STEVE_TEST_WEB || "http://127.0.0.1:5198"

const sseClients = new Set()
let sseHead = 1
const publish = (o) => {
  const n = ++sseHead
  const chunk = `id: fixture:${n}\ndata: ${JSON.stringify(o)}\n\n`
  for (const c of sseClients) c.write(chunk)
}
const sse = createServer((req, res) => {
  res.writeHead(200, { "content-type": "text/event-stream", "cache-control": "no-cache" })
  res.write(": ok\n\n")
  sseClients.add(res)
  req.on("close", () => sseClients.delete(res))
})
await new Promise((r) => sse.listen(0, "127.0.0.1", r))
const ssePort = sse.address().port

const now = Date.now()
const DAY_MS = 86_400_000
const ws = { id: "default", name: "默认", description: "", item_prefix: "ST", sort: 0, created: 0 }
const bots = [
  { id: "steve", name: "Steve", role: "工作空间协调者", main: true, harness: "claude-code", model: null, reasoning_effort: null, rules: "", persona: "", proactive: 1, accept_mode: "inherit", perm_mode: "auto", avatar: { color: "#8b7cf6" }, default_project: null, prompt: null, device: null, enabled: true, revision: 1, updated: 0, workspaces: ["default"], memories: 0 },
  { id: "dev", name: "开发", role: "前后端实现", main: false, harness: "codex", model: null, reasoning_effort: null, rules: "", persona: "", proactive: 1, accept_mode: "inherit", perm_mode: "auto", avatar: { color: "#14b8a6" }, default_project: null, prompt: null, device: null, enabled: true, revision: 1, updated: 0, workspaces: ["default"], memories: 0 },
]
const projects = [
  { id: "prj_core", ws: "default", name: "Steve 核心", root: "/workspace/steve", desc: "", status: "active", created: 0 },
  { id: "prj_life", ws: "default", name: "家庭生活", root: "", desc: "", status: "active", created: 0 },
]
const tags = [
  { id: "tag_perf", ws: "default", name: "性能", cat: "domain", desc: "", by: "user", created: "2026-11-01" },
  { id: "tag_home", ws: "default", name: "旅行", cat: "domain", desc: "", by: "user", created: "2026-11-01" },
]

function makeProposal(fields) {
  return {
    id: fields.id,
    workspace_id: "default",
    no: fields.no ?? 1,
    code: fields.code ?? `PRP-${fields.no ?? 1}`,
    title: fields.title,
    status: fields.status ?? "resting",
    source_kind: fields.source_kind ?? "channel_msg",
    source_quote: fields.source_quote ?? "原话摘录内容",
    source_link: fields.source_link ?? "#/channels/c1",
    source_thread_key: null,
    source_external_ref: null,
    project_id: fields.project_id ?? null,
    project_name: fields.project_name ?? null,
    project_assign_mode: fields.project_assign_mode ?? "inherited",
    tags: fields.tags ?? [],
    suggested_tag: fields.suggested_tag ?? null,
    proposer_party_id: fields.proposer_party_id ?? "p_lin",
    proposer_name: fields.proposer_name ?? "林同事",
    beneficiary_party_id: null,
    beneficiary_name: fields.beneficiary_name ?? "",
    owner_party_id: fields.owner_party_id ?? null,
    owner_name: fields.owner_name ?? "",
    conclusion: fields.conclusion ?? "可先纳入提议池，等合适窗口处理。",
    known_context: fields.known_context ?? "当前版本已有基础入口，不影响主流程。",
    options: fields.options ?? [
      { id: "opt_a", title: "方案 A：增量改造", summary: "沿现有结构轻量改造", pros: ["改动小"], cons: ["需后续观察"], recommended: true, chosen: false },
      { id: "opt_b", title: "方案 B：重写模块", summary: "重构边界更干净", pros: ["结构清"], cons: ["耗时较长"], recommended: false, chosen: false },
    ],
    recommendation: fields.recommendation ?? "优先采用方案 A，验证效果后再扩。",
    why_parked: fields.why_parked ?? "不急着本周动手，先收集同源场景。",
    capability_kind: fields.capability_kind ?? "can_do",
    capability_hint: fields.capability_hint ?? "",
    capability_connect_target: null,
    wake_kind: fields.wake_kind ?? "none",
    wake_at: fields.wake_at ?? null,
    wake_lead_ms: 0,
    wake_condition_label: fields.wake_condition_label ?? "",
    wake_target_ref: null,
    wake_triggered_at: null,
    wake_trigger_note: "",
    snooze_until: null,
    occurrences: fields.occurrences ?? 1,
    first_seen_at: now - 10 * DAY_MS,
    last_mentioned_at: now - DAY_MS,
    started_item_id: fields.started_item_id ?? null,
    started_item_title: null,
    started_mode: fields.started_mode ?? null,
    started_at: fields.started_at ?? null,
    done_at: null,
    dismissed_at: null,
    dismiss_reason: null,
    archived_at: null,
    merged_into_id: null,
    parent_synthesis_reason: fields.parent_synthesis_reason ?? null,
    link_reason: fields.link_reason ?? "与同群近期讨论命中同一对话线索。",
    origin_offer_message_id: null,
    origin_offer_id: null,
    attention_due: fields.attention_due ?? false,
    attention_reason: fields.attention_reason ?? null,
    created_by: "steve",
    created_at: fields.created_at ?? (now - 12 * DAY_MS),
    updated_at: now - DAY_MS,
  }
}

function createFixture() {
  const proposals = [
    // 6 attention proposals so "该看了" cap at 5 & "查看全部 6 条" is tested + 2 share prj_core
    makeProposal({ id: "prp_att_1", no: 1, code: "PRP-1", title: "群里讨论：统一接口错误码", attention_due: true, attention_reason: "repeated", occurrences: 3, project_id: "prj_core", project_name: "Steve 核心", source_kind: "channel_msg", proposer_name: "张工", tags: ["tag_perf"], capability_kind: "can_do" }),
    makeProposal({ id: "prp_att_2", no: 2, code: "PRP-2", title: "评审合并后跟进：补充连接池压测", attention_due: true, attention_reason: "wake_due", project_id: "prj_core", project_name: "Steve 核心", source_kind: "review", proposer_name: "陈审", tags: ["tag_perf"], capability_kind: "can_do" }),
    makeProposal({ id: "prp_att_3", no: 3, code: "PRP-3", title: "周末家长会日程准备清单", attention_due: true, attention_reason: "date_soon", source_kind: "manual", proposer_name: "李总", owner_party_id: "me", owner_name: "李总", project_id: "prj_life", project_name: "家庭生活", tags: ["tag_home"], capability_kind: "owner_only" }),
    makeProposal({ id: "prp_att_4", no: 4, code: "PRP-4", title: "邮件建议：季度报销流程简化", attention_due: true, attention_reason: "event_triggered", source_kind: "mail", proposer_name: "财务王姐", capability_kind: "need_connect", capability_hint: "需要配置飞书审批连接" }),
    makeProposal({ id: "prp_att_5", no: 5, code: "PRP-5", title: "交付报告建议：补充竞品延时对比", attention_due: true, attention_reason: "snooze_expired", source_kind: "item_delivery", proposer_name: "产品林" }),
    makeProposal({ id: "prp_att_6", no: 6, code: "PRP-6", title: "Steve 发现：夜间日志轮转告警", attention_due: true, attention_reason: "repeated", source_kind: "steve_found", proposer_name: "Steve" }),

    // Resting grouped by project (prj_core: 3, prj_life: 1, unassigned: 2)
    makeProposal({ id: "prp_rest_1", no: 7, code: "PRP-7", title: "导出流控接入背压指标", project_id: "prj_core", project_name: "Steve 核心", tags: ["tag_perf"], created_at: now - 35 * DAY_MS }),
    makeProposal({ id: "prp_rest_2", no: 8, code: "PRP-8", title: "批量导入支持断点续传", project_id: "prj_core", project_name: "Steve 核心", tags: ["tag_perf"] }),
    makeProposal({ id: "prp_rest_3", no: 9, code: "PRP-9", title: "工作流缓存键补上版本号", project_id: "prj_core", project_name: "Steve 核心", tags: [] }),
    makeProposal({ id: "prp_life_1", no: 10, code: "PRP-10", title: "十一出行预订高铁与酒店", project_id: "prj_life", project_name: "家庭生活", tags: ["tag_home"], proposer_name: "家人", wake_kind: "calendar_day" }),
    makeProposal({ id: "prp_un_1", no: 11, code: "PRP-11", title: "整理跨团队周会纪要模板", project_id: null, project_name: null, project_assign_mode: "unassigned" }),

    // Observing
    makeProposal({ id: "prp_obs_1", no: 12, code: "PRP-12", title: "超出本周上限：优化启动耗时统计", status: "observing", project_id: "prj_core", project_name: "Steve 核心" }),

    // Closed
    makeProposal({ id: "prp_done_1", no: 13, code: "PRP-13", title: "已开工的历史建议", status: "started", started_item_id: "ST-99", project_id: "prj_core", project_name: "Steve 核心" }),
  ]

  let settings = {
    workspace_id: "default",
    weekly_cap_mode: "limit",
    weekly_cap_limit: 35,
    weekly_digest_enabled: true,
    auto_archive_days: 90,
    repetition_wake_threshold: 3,
    last_digest_sent_at: null,
    revision: 1,
    updated_by: "owner",
    updated_at: now - DAY_MS,
  }

  let auditLogs = [
    {
      id: "aud_skip_1",
      workspace_id: "default",
      proposal_id: null,
      item_id: null,
      action: "skipped_maintenance",
      title: "chore(deps): bump patch lockfile",
      summary: "纯维护类变更跳过提议池",
      reason: "is_maintenance = true",
      source_kind: "review",
      source_link: "#/items/ST-101",
      actor: "steve",
      undo_kind: null,
      undoable: false,
      undone_at: null,
      created_at: now - 3600_000,
    },
  ]

  const parentItem = itemView({
    id: "ST-200",
    title: "Q4 接口可靠性与导出流水线升级",
    state: { kind: "active" },
    bot_id: "steve",
    project_id: "prj_core",
    goals: 1,
    plan_total: 6,
    plan_done: 4,
    created: now - 3 * DAY_MS,
    updated: now - 10_000,
  })
  const ordinaryItem = itemView({
    id: "ST-101",
    title: "普通单一任务事项",
    state: { kind: "active" },
    bot_id: "dev",
    project_id: "prj_core",
    goals: 1,
    created: now - DAY_MS,
    updated: now - 5_000,
  })
  const childItems = [
    itemView({ id: "ST-201", title: "拆出错误码映射表", state: { kind: "closed", outcome: "finished", by: "steve" }, bot_id: "dev", project_id: "prj_core", parent: "ST-200" }),
    itemView({ id: "ST-202", title: "补齐连接池压测脚本", state: { kind: "closed", outcome: "finished", by: "steve" }, bot_id: "dev", project_id: "prj_core", parent: "ST-200" }),
    itemView({ id: "ST-203", title: "流控背压指标暴露", state: { kind: "closed", outcome: "finished", by: "steve" }, bot_id: "dev", project_id: "prj_core", parent: "ST-200" }),
    itemView({ id: "ST-204", title: "断点续传校验逻辑", state: { kind: "closed", outcome: "finished", by: "steve" }, bot_id: "dev", project_id: "prj_core", parent: "ST-200" }),
    itemView({ id: "ST-205", title: "灰度和指标文档更新", state: { kind: "active" }, bot_id: "dev", project_id: "prj_core", parent: "ST-200" }),
  ]

  const itemMap = new Map([parentItem, ordinaryItem, ...childItems].map((x) => [x.id, x]))

  const parentWorkflow = {
    run: {
      id: "wf_parent_200",
      parent_item_id: "ST-200",
      parent_cycle: 1,
      goal_version: 1,
      status: "running",
      active_script_version: 1,
      run_revision: 5,
      single_session_override: false,
      cycle_attempts_used: 5,
      cycle_attempts_limit: 12,
      script_versions_used: 1,
      script_versions_limit: 4,
      review_gate: { status: "verified", reason: null },
      created_at: now - 2 * DAY_MS,
      updated_at: now - 10_000,
      calls: [
        { id: "c_1", phase: "build", title: "拆出错误码映射表", prompt_preview: "", occurrence: 1, is_review: false, status: "completed", created_at: now - 300_000, updated_at: now - 200_000 },
        { id: "c_2", phase: "build", title: "补齐连接池压测脚本", prompt_preview: "", occurrence: 1, is_review: false, status: "completed", created_at: now - 280_000, updated_at: now - 180_000 },
        { id: "c_3", phase: "build", title: "流控背压指标暴露", prompt_preview: "", occurrence: 1, is_review: false, status: "completed", created_at: now - 260_000, updated_at: now - 160_000 },
        { id: "c_4", phase: "build", title: "断点续传校验逻辑", prompt_preview: "", occurrence: 1, is_review: false, status: "completed", created_at: now - 240_000, updated_at: now - 140_000 },
        { id: "c_5", phase: "verify", title: "灰度和指标文档更新", prompt_preview: "", occurrence: 1, is_review: false, status: "dispatched", created_at: now - 120_000, updated_at: now - 10_000 },
      ],
      attempts: [
        { id: "a_1", call_id: "c_1", attempt_no: 1, child_item_id: "ST-201", child_title: "拆出错误码映射表", bot_id: "dev", harness: "codex", status: "succeeded", created_at: now - 300_000, settled_at: now - 200_000 },
        { id: "a_2", call_id: "c_2", attempt_no: 1, child_item_id: "ST-202", child_title: "补齐连接池压测脚本", bot_id: "dev", harness: "codex", status: "succeeded", created_at: now - 280_000, settled_at: now - 180_000 },
        { id: "a_3", call_id: "c_3", attempt_no: 1, child_item_id: "ST-203", child_title: "流控背压指标暴露", bot_id: "dev", harness: "codex", status: "succeeded", created_at: now - 260_000, settled_at: now - 160_000 },
        { id: "a_4", call_id: "c_4", attempt_no: 1, child_item_id: "ST-204", child_title: "断点续传校验逻辑", bot_id: "dev", harness: "codex", status: "succeeded", created_at: now - 240_000, settled_at: now - 140_000 },
        { id: "a_5", call_id: "c_5", attempt_no: 1, child_item_id: "ST-205", child_title: "灰度和指标文档更新", bot_id: "dev", harness: "codex", status: "dispatched", created_at: now - 120_000 },
      ],
    },
  }

  let parentProposals = {
    item_id: "ST-200",
    is_parent_synthesis: true,
    proposals: [
      { id: "prp_src_1", code: "PRP-21", title: "统一接口错误码", status: "started", source_kind: "channel_msg", source_quote: "前端建议把错误码口径统一成枚举。", source_link: "#/channels/c1", chosen_option_title: "方案 A：增量改造", recommendation: "增量对齐", proposer_party_id: "p_zhang", proposer_name: "张工", owner_party_id: "me", owner_name: "Owner", started_mode: "parent_synthesis", parent_synthesis_reason: null, matched_call_id: "c_5", matched_child_item_id: "ST-205" },
      { id: "prp_src_2", code: "PRP-22", title: "补充连接池压测", status: "started", source_kind: "review", source_quote: "合并评审时约定补一组压测脚本。", source_link: "#/items/ST-88", chosen_option_title: null, recommendation: "用已有压测夹具跑通", proposer_party_id: "p_chen", proposer_name: "陈审", owner_party_id: null, owner_name: "", started_mode: "parent_synthesis", parent_synthesis_reason: null, matched_call_id: "c_2", matched_child_item_id: "ST-202" },
      { id: "prp_src_unsplit", code: "PRP-23", title: "历史兼容开关清理", status: "started", source_kind: "steve_found", source_quote: "还有一条待拆解的历史兼容开关。", source_link: "#/items/ST-77", chosen_option_title: null, recommendation: "若当前周期不动，可退回池子", proposer_party_id: "p_wang", proposer_name: "王同事", owner_party_id: null, owner_name: "", started_mode: "parent_synthesis", parent_synthesis_reason: null, matched_call_id: null, matched_child_item_id: null },
    ],
    active_count: 3,
    returned_count: 0,
  }

  const calls = {
    synthesize: [],
    assign: [],
    settingsUpdate: [],
    auditUndo: [],
    returnFromParent: [],
    dismiss: [],
    merge: [],
  }

  return {
    proposals,
    get settings() { return settings },
    set settings(v) { settings = v },
    get auditLogs() { return auditLogs },
    set auditLogs(v) { auditLogs = v },
    itemMap,
    parentWorkflow,
    parentProposals,
    calls,
  }
}

const DEFAULT_STEP_TIMEOUT_MS = 20_000
const errors = []
const state = createFixture()
const page = await browser.newPage({ locale: "zh-CN", viewport: { width: 1280, height: 860 }, reducedMotion: "reduce" })
page.setDefaultTimeout(DEFAULT_STEP_TIMEOUT_MS)
page.on("pageerror", (e) => errors.push(e.message))
page.on("console", (m) => { if (m.type() === "error" && m.text().includes("Base UI:")) errors.push(m.text()) })

await page.route(
  (u) => u.origin !== base || u.pathname === "/auth/hello" || u.pathname.startsWith("/api/"),
  async (route) => {
  const req = route.request(), u = new URL(req.url()), p = u.pathname, method = req.method()
  if (u.origin !== base) return route.abort()
  if (p === "/auth/hello") return route.fulfill({ json: { name: "steve", version: "fixture", api: 2, login: { token: false, oidc: false } } })
  if (!p.startsWith("/api/")) return route.continue()
  if (p === "/api/stream") return route.continue({ url: `http://127.0.0.1:${ssePort}${u.pathname}${u.search}` })
  if (p === "/api/shell") return route.fulfill({ json: { modules: { feishuRegistration: false }, version: "fixture", web_version: "fixture", owner: true, workspace: ws, workspaces: [ws], bots, allBots: bots.map((b) => ({ id: b.id, name: b.name, workspaces: b.workspaces })), projects, tags, tagUses: {}, settings: { onboard: "1" }, devices: [], runtimes: [] } })
  if (p === "/api/me") return route.fulfill({ json: { user: { id: "u1", name: "Owner", party_id: "me", email: null, role: "owner" }, version: "fixture", web_version: "fixture" } })
  if (p === "/api/snapshot") return route.fulfill({ json: snapshotViews({ item: [...state.itemMap.values()], session: [], decision: [] }, { rev: 1, cursor: "fixture:1" }) })
  if (p === "/api/views") return route.fulfill({ json: viewsResponse([...state.itemMap.values()], 1) })
  if (p === "/api/summary") return route.fulfill({ json: { ws: "default", workspace_name: "默认", thinking: false, hold: null } })
  if (p === "/api/notifications" || p === "/api/runtimes" || p === "/api/people/me/avatar") return route.fulfill({ json: [] })
  if (p === "/api/plugins/themes") return route.fulfill({ json: { themes: [] } })
  if (p === "/api/devices" || p === "/api/bot-teams" || p === "/api/conversations") return route.fulfill({ json: { devices: [], teams: [], conversations: [], total: 0 } })
  if (p === "/api/tags") return route.fulfill({ json: { tags, uses: {} } })

  if (p === "/api/proposals" && method === "GET") {
    const q = (u.searchParams.get("q") || "").trim().toLowerCase()
    const matchQ = (x) => !q || x.title.toLowerCase().includes(q) || x.proposer_name.toLowerCase().includes(q)
    const attention = state.proposals.filter((x) => x.status === "resting" && x.attention_due && matchQ(x))
    const resting = state.proposals.filter((x) => x.status === "resting" && !x.attention_due && matchQ(x))
    const observing = state.proposals.filter((x) => x.status === "observing" && matchQ(x))
    const started_or_closed = state.proposals.filter((x) => ["started", "done", "dismissed", "archived", "merged"].includes(x.status) && matchQ(x))
    return route.fulfill({
      json: {
        attention,
        attention_total: attention.length,
        resting,
        observing,
        started_or_closed,
        projects: projects.map((pr) => ({ id: pr.id, name: pr.name, count: resting.filter((r) => r.project_id === pr.id).length })),
        unassigned_count: resting.filter((r) => !r.project_id).length,
        stale_cleanup_hint: { stale_count: 1, threshold_days: 30 },
        weekly_auto_used: 12,
        settings: state.settings,
      },
    })
  }

  if (p === "/api/proposals/synthesize" && method === "POST") {
    const body = req.postDataJSON()
    state.calls.synthesize.push(body)
    for (const pid of body.proposal_ids) {
      const target = state.proposals.find((x) => x.id === pid)
      if (target) {
        target.status = "started"
        target.started_item_id = "ST-200"
      }
    }
    publish(patchFrame([{ type: "item", op: "upsert", id: "ST-200", view: state.itemMap.get("ST-200") }], 2))
    return route.fulfill({ json: { item_id: "ST-200", proposals: state.proposals.filter((x) => body.proposal_ids.includes(x.id)) } })
  }

  if (p === "/api/proposals/batch-assign-project" && method === "POST") {
    const body = req.postDataJSON()
    state.calls.assign.push(body)
    for (const pid of body.proposal_ids) {
      const target = state.proposals.find((x) => x.id === pid)
      if (target) {
        target.project_id = body.project_id
        target.project_name = projects.find((pr) => pr.id === body.project_id)?.name ?? null
      }
    }
    return route.fulfill({ json: { updated: body.proposal_ids.length } })
  }

  if (p === "/api/proposals/settings" && method === "GET") return route.fulfill({ json: state.settings })
  if (p === "/api/proposals/settings" && method === "PUT") {
    const body = req.postDataJSON()
    state.calls.settingsUpdate.push(body)
    const prevCap = state.settings.weekly_cap_limit
    state.settings = {
      ...state.settings,
      weekly_cap_mode: body.weekly_cap_mode,
      weekly_cap_limit: body.weekly_cap_limit,
      weekly_digest_enabled: body.weekly_digest_enabled,
      revision: state.settings.revision + 1,
    }
    state.auditLogs.unshift({
      id: `aud_cap_${state.auditLogs.length + 1}`,
      workspace_id: "default",
      proposal_id: null,
      item_id: null,
      action: "settings_updated",
      title: `每周自动入池上限：${prevCap} → ${body.weekly_cap_limit}`,
      summary: "设置已保存",
      reason: "",
      source_kind: "manual",
      source_link: "#/settings/proposals",
      actor: "owner",
      undo_kind: "settings_restore",
      undoable: true,
      undone_at: null,
      created_at: now,
    })
    return route.fulfill({ json: state.settings })
  }

  if (p === "/api/proposals/filter-rules") return route.fulfill({ json: { rules: [] } })
  if (p === "/api/proposals/audit") return route.fulfill({ json: { logs: state.auditLogs } })

  const undoMatch = /^\/api\/proposals\/audit\/([^/]+)\/undo$/.exec(p)
  if (undoMatch && method === "POST") {
    const aid = decodeURIComponent(undoMatch[1])
    state.calls.auditUndo.push(aid)
    const row = state.auditLogs.find((a) => a.id === aid)
    if (row) {
      row.undone_at = now
      state.settings = { ...state.settings, weekly_cap_limit: 35, revision: state.settings.revision + 1 }
    }
    return route.fulfill({ json: row ?? {} })
  }

  const propDetail = /^\/api\/proposals\/([^/]+)$/.exec(p)
  if (propDetail && method === "GET") {
    const id = decodeURIComponent(propDetail[1])
    const found = state.proposals.find((x) => x.id === id) ?? state.proposals[0]
    return route.fulfill({
      json: {
        proposal: found,
        links: [],
        mentions: [{ id: "m_1", proposal_id: found.id, source_kind: found.source_kind, source_quote: found.source_quote, source_link: found.source_link, source_external_ref: null, actor_party_id: found.proposer_party_id, actor_name: found.proposer_name, note: "", mentioned_at: now - 3600_000 }],
        external_links: [],
        related_proposals: [],
      },
    })
  }

  const propPull = /^\/api\/proposals\/([^/]+)\/pull$/.exec(p)
  if (propPull && method === "POST") {
    const id = decodeURIComponent(propPull[1])
    const target = state.proposals.find((x) => x.id === id)
    if (target) target.status = "resting"
    return route.fulfill({ json: target ?? {} })
  }

  const propOpt = /^\/api\/proposals\/([^/]+)\/option$/.exec(p)
  if (propOpt && method === "POST") {
    const id = decodeURIComponent(propOpt[1])
    const body = req.postDataJSON()
    const target = state.proposals.find((x) => x.id === id)
    if (target) target.options = target.options.map((o) => ({ ...o, chosen: o.id === body.option_id }))
    return route.fulfill({ json: target ?? {} })
  }

  const propDismiss = /^\/api\/proposals\/([^/]+)\/dismiss$/.exec(p)
  if (propDismiss && method === "POST") {
    const id = decodeURIComponent(propDismiss[1])
    const body = req.postDataJSON()
    state.calls.dismiss.push({ id, body })
    const target = state.proposals.find((x) => x.id === id)
    if (target) {
      target.status = "dismissed"
      target.dismiss_reason = body.reason
    }
    return route.fulfill({ json: target ?? {} })
  }

  const propReturn = /^\/api\/proposals\/([^/]+)\/return$/.exec(p)
  if (propReturn && method === "POST") {
    const id = decodeURIComponent(propReturn[1])
    const body = req.postDataJSON()
    state.calls.returnFromParent.push({ id, body })
    state.parentProposals = {
      ...state.parentProposals,
      proposals: state.parentProposals.proposals.map((r) =>
        r.id === id ? { ...r, status: "resting", parent_synthesis_reason: body.reason } : r,
      ),
      active_count: state.parentProposals.active_count - 1,
      returned_count: state.parentProposals.returned_count + 1,
    }
    return route.fulfill({ json: state.proposals[0] })
  }

  const itemPropMatch = /^\/api\/items\/([^/]+)\/proposals$/.exec(p)
  if (itemPropMatch) {
    const id = decodeURIComponent(itemPropMatch[1])
    if (id === "ST-200") return route.fulfill({ json: state.parentProposals })
    return route.fulfill({ json: { item_id: id, is_parent_synthesis: false, proposals: [], active_count: 0, returned_count: 0 } })
  }

  const itemWfMatch = /^\/api\/items\/([^/]+)\/workflow$/.exec(p)
  if (itemWfMatch) {
    const id = decodeURIComponent(itemWfMatch[1])
    return route.fulfill({ json: id === "ST-200" ? state.parentWorkflow : { run: null } })
  }

  const itemGitMatch = /^\/api\/items\/([^/]+)\/git$/.exec(p)
  if (itemGitMatch) {
    return route.fulfill({ json: { status: "no_workspace", branch: null, base: null, worktree: null, head: null, dirty: false, dirty_files: 0, merged: false, commits: [], total_commits: 0, omitted_commits: 0, files: [], total_files: 0, omitted_files: 0, total_added: 0, total_removed: 0, truncated: false } })
  }

  if (p.startsWith("/api/stats/")) {
    return route.fulfill({ status: 404, json: { error: "not mocked" } })
  }

  const itemDetailMatch = /^\/api\/items\/([^/]+)$/.exec(p)
  if (itemDetailMatch) {
    const id = decodeURIComponent(itemDetailMatch[1])
    const iv = state.itemMap.get(id)
    if (iv) {
      return route.fulfill({
        json: {
          id,
          source: ["对话", "chat"],
          cwd: id === "ST-200" ? "/workspace/steve" : null,
          branch: null,
          plan: id === "ST-200" ? [["拆出错误码映射表", 1], ["补齐连接池压测脚本", 1], ["流控背压指标暴露", 1], ["断点续传校验逻辑", 1], ["灰度和指标文档更新", 0]] : [],
          goalsList: [{ version: 1, text: id === "ST-200" ? "合并推进核心可靠性升级，拆分子任务并行交付。" : iv.title, created: now - DAY_MS }],
          planRounds: [],
          timeline: [{ id: 1, ts: now - 60_000, actor: "steve", kind: "sys", text: "建立事项", session_id: null }],
          artifacts: [],
          annotations: [],
          queued: [],
          dependency_wait: null,
          dispatch: null,
          placement: null,
        },
      })
    }
  }

  return route.fulfill({ status: 200, json: {} })
})

await page.addInitScript(() => {
  localStorage.setItem("steve-lang", "zh-CN")
  localStorage.setItem("steve-onboarded", "1")
  localStorage.setItem("steve-theme", "light")
})

try {
// 1. Main page (#/proposals): cap-at-5, show all, capability cue, stale hint, observing pull, no permanent weekly cap
await page.goto(base + "/#/proposals")
await page.locator('[data-proposals-attention]').waitFor()
assert.equal(await page.locator('[data-proposals-attention] [data-proposal-row]').count(), 5, "该看了 initially shows 5 rows")
assert.match(await page.locator('[data-proposal-row="prp_att_3"]').innerText(), /需本人处理/)
assert.ok(await page.locator('[data-attention-synthesis-suggest]').isVisible(), "non-automatic same-project synthesis suggestion appears")
assert.equal(await page.locator('[data-proposal-cap-settings]').count(), 0, "main page must not show permanent weekly cap settings")
await page.locator('[data-attention-toggle]').click()
assert.equal(await page.locator('[data-proposals-attention] [data-proposal-row]').count(), 6, "showAll reveals 6th row")
await page.locator('[data-proposals-observing-toggle]').click()
await page.locator('[data-proposal-pull="prp_obs_1"]').click()
await page.locator('[data-proposals-observing-hint]').waitFor({ state: "detached" })

// 2. Resting groups: project/tag toggle, no checkboxes before selection mode, single-project synthesis
await page.locator('[data-resting-tab="tag"]').click()
assert.ok(await page.locator('[data-proposal-group="tag_perf"]').isVisible())
await page.locator('[data-resting-tab="project"]').click()
await page.locator('[data-proposal-group-toggle="prj_core"]').click()
assert.equal(await page.locator('[data-proposal-select-box]').count(), 0, "checkboxes appear ONLY in selection mode")
await page.locator('[data-project-select="prj_core"]').click()
assert.equal(await page.locator('[data-proposal-select-box="prp_rest_1"]').count(), 1)
await page.locator('[data-proposal-row="prp_rest_1"] button').first().click()
// Switching selection mode to prj_life clears prj_core selection -> cannot mix projects!
await page.locator('[data-project-select="prj_life"]').click()
assert.equal(await page.locator('[data-synthesis-open]').isDisabled(), true, "switching projects resets selection so cross-project mixing is impossible")
// Switch back to prj_core and select 2 proposals -> synthesize into ST-200
await page.locator('[data-project-select="prj_core"]').click()
await page.locator('[data-proposal-row="prp_rest_1"] button').first().click()
await page.locator('[data-proposal-row="prp_rest_2"] button').first().click()
await page.locator('[data-synthesis-open]').click()
await page.locator('[data-synthesis-dialog]').waitFor()
await page.locator('[data-synthesis-submit]').click()
await page.locator('[data-parent-synthesis-panel="ST-200"]').waitFor()
assert.equal(state.calls.synthesize.length, 1)
assert.deepEqual(state.calls.synthesize[0].proposal_ids.sort(), ["prp_rest_1", "prp_rest_2"])

// 3. Scene 5 Parent Synthesis Item vs Ordinary Item
await page.locator('[data-parent-sources-trigger]').click()
await page.locator('[data-parent-sources-popover]').waitFor()
// Owner ("Owner" / party_id "me") excluded from AvatarGroup -> participants count <= 3 external names (张工, 陈审, 王同事)
const avatarCount = await page.locator('[data-parent-participants] [role="img"], [data-parent-participants] span[aria-label]').count()
assert.ok(avatarCount >= 1 && avatarCount <= 3, "AvatarGroup renders external participants excluding owner")
assert.equal(await page.locator('[data-parent-subtasks-pane] [data-parent-done-fold]').isVisible(), true, ">3 done subtasks folded")
assert.equal(await page.locator('[data-parent-subtasks-pane] .bg-success').count(), 0, "no colored status pills in Scene 5 Quiet UI")
await page.locator('[data-parent-done-fold]').click()
assert.equal(await page.locator('[data-parent-subtask]').count(), 5, "all 5 subtasks visible after unfolding done rows")
// Click subtask c_5 to reveal ST-205 + source + [退回池子]
await page.locator('[data-parent-subtask="c_5"] button').first().click()
await page.locator('[data-parent-subtask-detail="c_5"]').waitFor()
await page.locator('[data-parent-return-proposal="prp_src_1"]').click()
await page.locator('[data-parent-return-dialog]').waitFor()
await page.locator('[data-parent-return-reason]').fill("本周期聚焦接口可靠性，该子项延后处理")
await page.locator('[data-parent-return-confirm]').click()
await page.locator('[data-parent-return-dialog]').waitFor({ state: "detached" })
assert.equal(state.calls.returnFromParent.length, 1)
await page.locator('[data-parent-tab="plan"]').click()
await page.locator('[data-parent-plan-pane]').waitFor()
await page.locator('[data-parent-tab="tree"]').click()
await page.locator('[data-parent-tree-pane]').waitFor()

// Ordinary item keeps parent synthesis panel hidden
await page.goto(base + "/#/items/ST-101")
await page.locator('[data-copy-id]').waitFor()
assert.equal(await page.locator('[data-parent-synthesis-panel]').count(), 0, "ordinary item must NOT render parent synthesis panel")

// 4. Proposal Drawer (option pick + dismiss reason)
await page.goto(base + "/#/proposals/prp_att_4")
await page.locator('[data-proposal-drawer="prp_att_4"]').waitFor()
await page.locator('[data-proposal-option="opt_b"]').click()
await page.locator('[data-proposal-dismiss]').click()
await page.locator('[data-proposal-dismiss-reason]').fill("已由财务系统自动生成模板")
await page.locator('[data-proposal-dismiss-confirm]').click()
assert.equal(state.calls.dismiss.length, 1)

// 5. Settings (#/settings/proposals): ONLY 2 cap modes + invalid cap + 2-step confirmation + audit undo
await page.goto(base + "/#/settings/proposals")
await page.locator('[data-proposals-settings-pane]').waitFor()
assert.equal(await page.locator('[data-cap-mode]').count(), 2, "only unlimited and limit modes allowed (no presets)")
const numInput = page.locator('input[data-proposal-cap-input]')
await numInput.fill("2")
assert.equal(await page.locator('[data-proposal-settings-save]').isDisabled(), true, "invalid limit disables save")
await numInput.fill("20")
await page.locator('[data-proposal-settings-save]').click()
await page.locator('[data-proposal-cap-confirm]').waitFor()
assert.match(await page.locator('[data-proposal-cap-confirm]').innerText(), /35.*20/)
await page.locator('[data-proposal-cap-confirm]').getByRole("button", { name: "确认修改" }).click()
await page.locator('[data-proposal-cap-confirm]').waitFor({ state: "detached" })
assert.equal(state.calls.settingsUpdate.length, 1)
assert.equal(state.calls.settingsUpdate[0].weekly_cap_limit, 20)
await page.locator('[data-proposal-settings-audit-link]').click()
await page.locator('[data-proposals-audit-list]').waitFor()
await page.locator('[data-audit-undo]').first().click()
assert.equal(state.calls.auditUndo.length, 1)

assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true, "no horizontal overflow")
assert.deepEqual(errors, [])
} catch (err) {
  const url = await page.url()
  const body = await page.evaluate(() => document.body?.innerText?.slice(0, 600) ?? "").catch(() => "")
  console.error("proposals.browser failure context:", { url, errors, body })
  throw err
} finally {
  for (const c of sseClients) c.destroy()
  sse.close()
  await browser.close()
}
console.log(JSON.stringify({ passed: true, checks: ["list", "project-tag-synthesis", "drawer", "settings-2-mode-confirm-undo", "scene5-parent-vs-ordinary"] }))
