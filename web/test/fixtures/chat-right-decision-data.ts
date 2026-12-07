/* Typed wire fixtures for chat-right-decision.browser.mjs. Zero real names or private company data. */
import type { DecisionAnswer } from "../../src/api.ts"
import type { ROutContext } from "../../src/api/channels.ts"
import type { ById, DecisionView, ItemView, MessageView, PageOf, SessionView, Snapshot } from "../../src/gen/index.ts"
import { decisionView, itemView, messageView, pageResponse, sessionView, snapshotViews, viewsResponse } from "./wire-views.ts"

export const TZ = "Asia/Shanghai"
export const NOW = Date.UTC(2026, 11, 7, 6, 30, 0) // 14:30 Asia/Shanghai
export const WS_ID = "ws_d1"

export const workspaceFixture = {
  id: WS_ID,
  name: "Acme Engineering",
  description: "",
  item_prefix: "ST",
  sort: 0,
  created: 0,
  role: "owner",
}

export const projectsFixture = [
  { id: "proj_bill", workspace_id: WS_ID, name: "billing-api", description: "Billing service", device_id: "dev_1", path: "/srv/billing-api", kind: "git", worktree: false, default_bot: null, release: null, archived: false, created: 0, updated: 0 },
  { id: "proj_ops", workspace_id: WS_ID, name: "ops-handbook", description: "Runbooks", device_id: "dev_1", path: "/srv/ops-handbook", kind: "git", worktree: false, default_bot: null, release: null, archived: false, created: 0, updated: 0 },
]

export const botsFixture = [
  { id: "steve", name: "Steve", role: "Assistant", main: true, harness: "claude", model: "claude-opus-4", rules: "", persona: "", proactive: 1, accept_mode: "manual", perm_mode: "ask", avatar: {}, default_project: null, prompt: null, device: null, enabled: true, revision: 1, updated: 0, workspaces: [WS_ID] },
  { id: "bot_claude", name: "Claude Code", role: "Engineer", main: false, harness: "claude", model: "claude-opus-4", rules: "", persona: "", proactive: 1, accept_mode: "manual", perm_mode: "ask", avatar: {}, default_project: null, prompt: null, device: null, enabled: true, revision: 1, updated: 0, workspaces: [WS_ID] },
]

export const longIncomingExcerpt =
  "@你 麻烦确认今晚 18:00 账单服务灰度窗口与值守排班预案，详见群内完整消息。"

export const longIncomingText = [
  "@你 今晚 18:00 的账单服务灰度变更窗口前，有几项预案和值守口径需要你最终拍板：",
  "1. 值守排班是否按既定 B 组主备顺延？如果要切换成 C 组双人复核，需要提前半小时交接权限与告警路由。",
  "2. 灰度第一阶段先放 10% 内部校验流量，连续观察 15 分钟核心接口 P99 延迟、错误率与数据库连接池水位。",
  "3. 若任意一项核心 SLA 在 3 分钟内连续触发两次超时告警，值守人将直接执行回滚脚本 v2 切回上一稳定版本。",
  "4. 回滚完成后需要同步工单值班口和研发群状态摘要，避免下游批处理任务在重试窗口内重复写入账单流水。",
  "5. 本次变更已附上预发环境 3 倍峰值压测对比结果，CPU 与堆内存占用均处在安全余量内，无额外 schema 变更。",
  "6. 如果今晚 18:00 窗口顺利完成且 18:30 前无异常报警，将按既定发布清单把灰度比例放量到 50%。",
  "7. 客户端兼容开关默认保持开启，若观察到旧版请求重试激增，可先单独关闭新协议路由而不影响主链路。",
  "8. 确认无误后请在群里回复，我这边 17:45 锁窗口。",
].join("\n\n")

export const handoffQuestionText = [
  "「平台值班群」里 陈明 找你：今天傍晚的灰度变更窗口需要按哪个预案值守？",
  "为什么要你：你昨晚接手了账单服务的发布值守排班，需要确认是否直接发这份值守口径。",
  "可见范围：仅内部项目群可见，包含值班窗口与回滚联系路径。",
  "最近的对话：",
  "- 林远：昨晚压测通过后，风控侧也确认今天 18:00 后可以开灰度。",
  "- 陈明：收到，那今天傍晚的排班顺序还是按 B 组先上吗？",
  `→ 陈明：${longIncomingExcerpt}`,
].join("\n")

export function initialDecisions(): DecisionView[] {
  const fillers = Array.from({ length: 6 }, (_, idx) =>
    decisionView({
      id: `dc_fill_${idx + 1}`,
      ws: WS_ID,
      kind: idx === 0 ? "approve" : "ask",
      subject_type: "item",
      subject_id: `ST-${210 + idx}`,
      item_id: `ST-${210 + idx}`,
      question: { kind: "raw", text: `历史占位决策 #${idx + 1}：确认批处理任务指标采样周期与告警阈值是否按 5 分钟聚合。` },
      options: idx === 0 ? ["yes", "no"] : ["保持 5 分钟", "改回 1 分钟"],
      created: NOW - (60 - idx * 5) * 60_000,
    }),
  )
  return [
    ...fillers,
    decisionView({
      id: "dc_handoff",
      ws: WS_ID,
      kind: "ask",
      subject_type: "chan_message",
      subject_id: "cm_in_handoff",
      question: { kind: "raw", text: handoffQuestionText },
      draft: "今晚 18:00 先按 B 组值守开启 10% 灰度，观察 15 分钟错误率和 P99；若连续触发两次超时告警，直接按回滚脚本 v2 切回旧版并同步状态。",
      options: ["send_draft", "verbatim", "to_item", "done", "instruct"],
      created: NOW - 4 * 60_000,
      space_id: "sp_oncall",
    }),
    decisionView({
      id: "dc_session",
      ws: WS_ID,
      kind: "ask",
      subject_type: "item",
      subject_id: "sess_302",
      session_id: "sess_302",
      question: { kind: "raw", text: "日志采样脚本发现慢查询峰值，是否延长采样窗口至 30 分钟？" },
      draft: "当前已捕获 3 次超 800ms 的账单查询峰值，建议保留采样至本轮压测结束。",
      options: ["继续延长采样", "保持 5 分钟间隔"],
      requested_by: "bot_claude",
      created: NOW - 3 * 60_000,
    }),
    decisionView({
      id: "dc_approve",
      ws: WS_ID,
      kind: "approve",
      subject_type: "release",
      subject_id: "rel_301",
      item_id: "ST-301",
      question: { kind: "raw", text: "批准执行 ST-301 账单服务灰度发布并将变更合并至 release/2026-12-07 分支" },
      draft: "发布窗口：今日 18:00–18:30\n影响服务：billing-api 10% 灰度实例\n验证摘要：单元测试 142/142 通过，冒烟脚本全绿。",
      options: ["yes", "no"],
      requested_by: "bot_claude",
      created: NOW - 2 * 60_000,
    }),
    decisionView({
      id: "dc_chan_app",
      ws: WS_ID,
      kind: "approve",
      subject_type: "chan_message",
      subject_id: "cm_out_approve",
      question: { kind: "raw", text: "发送客户支持群的今晚维护窗口公告草稿" },
      draft: "各位好，我们计划于今晚 18:00 进行计费接口例行灰度升级，预计 30 分钟内完成，期间服务保持平滑可用。",
      options: ["yes", "no", "rewrite"],
      created: NOW - 1 * 60_000,
      space_id: "sp_support",
    }),
  ]
}

export function initialItems(): ItemView[] {
  const fillers = Array.from({ length: 6 }, (_, idx) =>
    itemView({
      id: `ST-${210 + idx}`,
      ws: WS_ID,
      no: 210 + idx,
      title: `批处理指标任务 ${idx + 1}`,
      waits: ["decision"],
      priority: "low",
      project_id: "proj_ops",
      bot_id: "steve",
      created: NOW - (60 - idx * 5) * 60_000,
      updated: NOW - (60 - idx * 5) * 60_000,
      goals: 1,
      plan_done: 1,
      plan_total: 2,
    }),
  )
  return [
    ...fillers,
    itemView({
      id: "ST-301",
      ws: WS_ID,
      no: 301,
      title: "账单服务灰度发布窗口确认",
      waits: ["decision"],
      priority: "high",
      star: true,
      project_id: "proj_bill",
      bot_id: "bot_claude",
      created: NOW - 30 * 60_000,
      updated: NOW - 2 * 60_000,
      goals: 1,
      plan_done: 3,
      plan_total: 4,
      has_branch: true,
    }),
  ]
}

export function initialSessions(): SessionView[] {
  return [
    sessionView({
      id: "sess_302",
      ws: WS_ID,
      no: 302,
      bot_id: "bot_claude",
      harness: "claude",
      model: "claude-opus-4",
      cwd: "/srv/billing-api",
      title: "日志采样脚本排查",
      status: "wait",
      created: NOW - 12 * 60_000,
      updated: NOW - 3 * 60_000,
    }),
  ]
}

export const chatMessagesFixture: MessageView[] = [
  messageView({ id: "m_origin_301", author: "me", text: "准备今晚 18:00 账单服务灰度，确认完指标后提审。", item_id: "ST-301", created: NOW - 31 * 60_000 }),
  messageView({ id: "m_steve_301", author: "steve", text: "已完成压测对比与发布清单，等你确认后发布。", item_id: "ST-301", created: NOW - 3 * 60_000 }),
]

export function handoffContextFixture(draft: string): ROutContext {
  return {
    space: { id: "sp_oncall", name: "平台值班群", kind: "group", external: false, member_count: 14 },
    as_you: true,
    ai_mark: true,
    persona: null,
    text: draft,
    why: "你昨晚接手了账单服务的发布值守排班，需要确认是否直接发这份值守口径。",
    disclosure: { verdict: "pass" },
    reply_to: { id: "cm_in_handoff", sender: "陈明", text: longIncomingText, at: NOW - 5 * 60_000 },
    before: [
      { id: "cm_prev_1", sender: "林远", text: "昨晚压测通过后，风控侧也确认今天 18:00 后可以开灰度。", at: NOW - 9 * 60_000 },
      { id: "cm_prev_2", sender: "陈明", text: "收到，那今天傍晚的排班顺序还是按 B 组先上吗？", at: NOW - 7 * 60_000 },
    ],
    open_url: "https://applink.feishu.cn/client/message/open?id=om_demo_1",
    open_provider: "feishu",
  }
}

export function chanApproveContextFixture(draft: string): ROutContext {
  return {
    space: { id: "sp_support", name: "客户支持值班群", kind: "group", external: true, member_count: 28 },
    as_you: false,
    ai_mark: false,
    persona: "Steve",
    text: draft,
    why: "涉及外部客户通道公告，发送前需要确认措辞与窗口时间。",
    disclosure: { verdict: "pass" },
    reply_to: { id: "cm_in_sup", sender: "周工", text: "今晚预计几点开始灰度维护？我们要在工单群同步公告。", at: NOW - 6 * 60_000 },
    before: [],
    open_url: "https://applink.feishu.cn/client/message/open?id=om_demo_2",
    open_provider: "feishu",
  }
}

export function itemDetailFixture(id: string, decisions: DecisionView[]) {
  if (id === "ST-301") {
    return {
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
      decisions: decisions.filter((d) => d.item_id === "ST-301"),
      dependents: [],
      annotations: [],
      thread: { follow: true, origin_msg: "m_origin_301" },
    }
  }
  return {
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
  }
}

export function createDecisionHarnessState() {
  const decisions = initialDecisions()
  const items = initialItems()
  const sessions = initialSessions()
  let rev = 1
  const decideCalls: Array<{ id: string; choice?: string; text?: string; revision?: number }> = []
  return {
    decisions,
    items,
    sessions,
    decideCalls,
    getRev: () => rev,
    snapshot(): Snapshot {
      return snapshotViews(
        {
          decision: decisions.filter((d) => d.status === "open"),
          item: items,
          session: sessions,
          message: { views: chatMessagesFixture, next: null, rev },
        },
        { epoch: "ep_dec", rev, cursor: String(rev) },
      )
    },
    views(kind: string, ids: string[]): ById {
      if (kind === "decision") {
        const found = decisions.filter((d) => ids.includes(d.id))
        const missing = ids.filter((id) => !found.some((d) => d.id === id))
        return viewsResponse(found, rev, missing)
      }
      return viewsResponse([], rev, [])
    },
    settledPage(): PageOf<DecisionView> {
      return pageResponse(decisions.filter((d) => d.status !== "open"), rev, null)
    },
    answer(id: string, body: { choice?: string; text?: string; revision?: number }): { rev: number; answer: DecisionAnswer } | null {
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
        const stillWaiting = decisions.some((d) => d.item_id === dec.item_id && d.status === "open")
        if (it && !stillWaiting) it.waits = (it.waits ?? []).filter((w) => w !== "decision")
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
