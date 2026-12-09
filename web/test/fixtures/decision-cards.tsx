import "../../src/index.css"
import { Toaster } from "@/components/ui/toaster"
import { SidebarProvider } from "@/components/ui/sidebar"
import { TooltipProvider } from "@/components/ui/tooltip"
import { api } from "../../src/api"
import type { DecisionView, ItemView } from "../../src/gen"
import { openDecisions } from "../../src/data/sync"
import { decisionCard, done, pendingCards, st, useStore } from "../../src/store"
import { DecisionCard } from "../../src/thread/decision-card"
import { mountFixture } from "./mount"
import {
  fixtureBot,
  fixtureDecisionAnswer,
  fixtureItemDetail,
  seedDecisionViews,
  seedItemViews,
} from "./view-data"
import { decisionView, itemView } from "./wire-views.ts"

const q = new URLSearchParams(location.search)
document.documentElement.classList.toggle(
  "dark",
  q.has("dark") || (!q.has("light") && matchMedia("(prefers-color-scheme: dark)").matches),
)
const lang = q.has("en") ? "en" : "zh-CN"
const includeRegressions = q.has("regressions")

const now = Date.UTC(2026, 10, 30, 8, 30)
const mkItem = (id: string, no: number, title: string): ItemView =>
  itemView({
    id,
    no,
    title,
    state: { kind: "active" },
    bot_id: "dev",
    source: "chat",
    created: now - 300_000,
    updated: now - 60_000,
    goals: 1,
    plan_total: 3,
    plan_done: 2,
  })

const items: ItemView[] = [
  mkItem("ST-260", 260, "修偶发浏览器测试超时"),
  mkItem("ST-261", 261, "调整浏览器测试并发上限"),
  mkItem("ST-262", 262, "推送修复分支并触发 CI"),
  mkItem("ST-263", 263, "排查并发压测端口超时"),
  mkItem("ST-264", 264, "核对长列表回归测试清单"),
]

const longChecklistBody = Array.from({ length: 12 }, (_, idx) =>
  `${idx + 1}. **第 ${idx + 1} 项回归**：验证结构化卡片字段校验、重写次数统计、默认模板兜底以及深浅色移动端排版完整性（含长清单折叠展开切换验证）`,
).join("\n")

const decisions: DecisionView[] = [
  decisionView({
    id: "dec_skill",
    kind: "confirm",
    subject_type: "agents_proposal",
    subject_id: "pp_skill_1",
    item_id: "ST-260",
    question: { kind: "raw", text: "把「修偶发测试方法」存成通用技能？" },
    options: ["yes", "no"],
    requested_by: "steve",
    created: now - 240_000,
    card: {
      title: "把「修偶发测试方法」存成通用技能？",
      impact: "同意后，以后修偶发测试的 Bot 都按这 5 步执行",
      body: [
        "1. **高并发复现**：先用循环压测稳定复现偶发超时",
        "2. 定位未清理异步状态或隐式等待竞态",
        "3. 用确定性信号替换固定 sleep",
        "4. 顺带检查同模块其他等待点",
        "5. **做 50 次顺序加并发压测**确认零失败",
      ].join("\n"),
      sources: [{ kind: "item", label: "ST-260 修偶发浏览器测试超时", href: "#/items/ST-260" }],
      options: [
        {
          id: "yes",
          label: "存成技能",
          effect: "写入工作区通用技能，后续同类排查默认按这 5 步执行",
          recommended: true,
        },
        {
          id: "no",
          label: "不用",
          effect: "只作为本次记录保留，不写入通用技能",
          recommended: false,
        },
      ],
      terms: [
        {
          term: "SKILL.md",
          plain: "给 Bot 复用的操作手册，后续同类任务会自动按步骤执行",
        },
      ],
      allow_free_text: false,
      fallback_used: false,
    },
  }),
  decisionView({
    id: "dec_ask",
    kind: "ask",
    subject_type: "question",
    subject_id: "sess_1",
    item_id: "ST-261",
    session_id: "sess_1",
    question: { kind: "raw", text: "浏览器并发上限放配置文件吗？" },
    options: ["default_env", "config_file"],
    requested_by: "dev",
    created: now - 180_000,
    card: {
      title: "浏览器并发上限放配置文件吗？",
      impact: "选默认 4 核后本地与 CI 都免配，仍支持环境变量覆盖",
      body: [
        "- **沿用默认 4 核**：适配本地与 4 vCPU CI，压测可用 `STEVE_BROWSER_JOBS` 覆写",
        "- **写入配置文件**：所有环境统一固定，调整需要改代码库配置",
      ].join("\n"),
      sources: [{ kind: "item", label: "ST-261 调整并发上限", href: "#/items/ST-261" }],
      options: [
        {
          id: "default_env",
          label: "默认 4 核并支持环境变量",
          effect: "本地和 4 vCPU CI 自动适配，需要压测时随时覆写",
          recommended: true,
        },
        {
          id: "config_file",
          label: "写入配置文件固定上限",
          effect: "所有环境统一固定上限，修改需要提交配置变更",
          recommended: false,
        },
      ],
      terms: [],
      allow_free_text: true,
      fallback_used: false,
    },
  }),
  decisionView({
    id: "dec_approve",
    kind: "approve",
    subject_type: "action",
    subject_id: "sess_2",
    item_id: "ST-262",
    session_id: "sess_2",
    question: { kind: "raw", text: "推送修复并触发完整 CI 验证？" },
    options: ["yes", "no"],
    requested_by: "dev",
    created: now - 120_000,
    card: {
      title: "推送修复并触发完整 CI 验证？",
      impact: "将向远端工作分支推送提交并启动 CI 检查，不会合并 main",
      body: [
        "- 推送当前分支提交到远端开发分支",
        "- 清理本地临时基准缓存目录",
        "- 触发 **Web + Rust** 完整 CI 检查",
      ].join("\n"),
      sources: [{ kind: "item", label: "ST-262 推送修复分支并触发 CI", href: "#/items/ST-262" }],
      options: [
        {
          id: "yes",
          label: "推送并跑 CI",
          effect: "推送工作分支并运行完整 CI，同时清理临时缓存",
          recommended: true,
        },
        {
          id: "no",
          label: "先不推送",
          effect: "改动先保留在本地，暂不上传远端分支",
          recommended: false,
        },
      ],
      terms: [
        {
          term: "worktree",
          plain: "独立隔离的工作副本目录，不影响你当前 main 分支上的文件",
        },
      ],
      allow_free_text: true,
      fallback_used: false,
    },
  }),
  decisionView({
    id: "dec_fail",
    kind: "fail",
    subject_type: "item",
    subject_id: "ST-263",
    item_id: "ST-263",
    question: { kind: "raw", text: "并发压测两次超时，继续排查吗？" },
    options: ["retry", "look", "drop"],
    requested_by: "steve",
    created: now - 60_000,
    card: {
      title: "并发压测两次超时，继续排查吗？",
      impact: "选择继续后，Bot 会隔离端口重跑压测以定位真实阻塞",
      body: [
        "- **中断原因**：headless Chromium 并发启动时固定端口占用冲突",
        "- **当前进度**：已完成前两轮回归脚本准备，未修改生产逻辑",
      ].join("\n"),
      sources: [{ kind: "item", label: "ST-263 排查并发压测端口超时", href: "#/items/ST-263" }],
      options: [
        {
          id: "retry",
          label: "隔离端口再试",
          effect: "保留现状并分配独立临时端口重新执行压测",
          recommended: true,
        },
        {
          id: "look",
          label: "我看下现场",
          effect: "暂停自动重试，交给你检查日志和线程状态",
          recommended: false,
        },
        {
          id: "drop",
          label: "暂缓处理",
          effect: "停止本次排查并把结果标为失败关闭",
          recommended: false,
        },
      ],
      terms: [],
      allow_free_text: false,
      fallback_used: false,
    },
  }),
  decisionView({
    id: "dec_fold",
    kind: "ask",
    subject_type: "question",
    subject_id: "sess_3",
    item_id: "ST-264",
    session_id: "sess_3",
    question: { kind: "raw", text: "按新拆分的 12 项清单回归吗？" },
    options: ["run_all", "core_only"],
    requested_by: "dev",
    created: now - 30_000,
    card: {
      title: "按新拆分的 12 项清单回归吗？",
      impact: "确认后，Bot 会按下方展开后的清单逐项完成回归测试",
      body: longChecklistBody,
      sources: [{ kind: "item", label: "ST-264 核对长列表回归测试清单", href: "#/items/ST-264" }],
      options: [
        {
          id: "run_all",
          label: "按全量清单验证",
          effect: "执行全部 12 项跨端与深浅色回归检查",
          recommended: true,
        },
        {
          id: "core_only",
          label: "先跑核心 4 项",
          effect: "只覆盖提问、审批、技能写入与失败兜底 4 项",
          recommended: false,
        },
      ],
      terms: [],
      allow_free_text: false,
      fallback_used: false,
    },
  }),
]

st.ready = true
st.bots = {
  steve: fixtureBot({ id: "steve", main: true, n: "Steve", color: "#8b7cf6" }),
  dev: fixtureBot({ id: "dev", main: false, n: "开发 Bot", color: "#14b8a6" }),
}
seedItemViews(items)
if (includeRegressions) {
  const regressionItems: ItemView[] = [
    mkItem("ST-265", 265, "来源链接白名单验证"),
    mkItem("ST-266", 266, "节点绑定与未推送提交"),
    mkItem("ST-267", 267, "截断标题解析器回归"),
    itemView({
      id: "ST-268",
      no: 268,
      title: "无默认 Bot 验收卡片",
      state: { kind: "active" },
      source: "chat",
      created: now - 10_000,
      updated: now - 5_000,
      goals: 1,
      plan_total: 1,
      plan_done: 1,
    }),
  ]
  seedItemViews([...items, ...regressionItems])
  const fullHandoffQuestion = [
    "「运维群」里 Alice 找你：今天能把发布窗口延后到晚上九点再执行吗？",
    "原因：需要等集成压测跑完。",
    "最近的对话：",
    "- Bob：我这边预检已经通过",
    "→ Alice：今天能把发布窗口延后到晚上九点再执行吗？",
  ].join("\n")
  const fullMemQuestion = "存为长期记忆吗？所有发给 Acme 的外部邮件必须使用英文并附带变更摘要"
  const fullToolCommand = "cargo test --workspace --exclude slow-browser-e2e -- --nocapture"
  seedDecisionViews([
    ...decisions,
    decisionView({
      id: "dec_xss_sources",
      kind: "ask",
      subject_type: "question",
      subject_id: "sess_xss",
      item_id: "ST-265",
      question: { kind: "raw", text: "核对来源链接协议？" },
      options: ["keep", "drop"],
      requested_by: "dev",
      created: now - 25_000,
      card: {
        title: "核对来源链接协议？",
        impact: "非白名单协议必须降级为不可点击标签。",
        body: "- 检查 `javascript:`、`data:`、`//evil.com` 与大写 `HTTPS://`",
        sources: [
          { kind: "item", label: "合法内链", href: "#/items/ST-265" },
          { kind: "pull_request", label: "大写外链", href: "HTTPS://example.com/pr/9" },
          { kind: "pull_request", label: "脚本注入", href: "javascript:alert(1)" },
          { kind: "mail", label: "数据链接", href: "data:text/html,<script>alert(1)</script>" },
          { kind: "chat", label: "协议相对", href: "//evil.example/phish" },
        ],
        options: [
          { id: "keep", label: "保留安全链接", effect: "仅保留白名单协议", recommended: true },
          { id: "drop", label: "放弃处理", effect: "关闭当前校验卡片", recommended: false },
        ],
        terms: [
          { term: "MCP", plain: "工具调用协议" },
          { term: "MCP", plain: "重复词条不应冲突" },
        ],
        allow_free_text: false,
        fallback_used: false,
      },
    }),
    decisionView({
      id: "dec_prompt_binding",
      kind: "propose",
      subject_type: "project_node_binding_proposal",
      subject_id: "bind_1",
      item_id: "ST-266",
      question: {
        kind: "key",
        template: {
          code: "project_node_binding_proposal",
          project_id: "proj_1",
          project_name: "steve",
          node_id: "node_1",
          node_name: "mac-mini",
          mode: "directory",
          path: "/srv/steve",
        },
      },
      options: ["confirm", "reject"],
      requested_by: "steve",
      created: now - 20_000,
      card: {
        title: "将 steve 绑定到 mac-mini？",
        impact: "同意后该节点将作为可执行环境。",
        body: "- **项目**：steve",
        sources: [],
        options: [
          { id: "confirm", label: "硬编码中文确认", effect: "验证节点并绑定", recommended: true },
          { id: "reject", label: "硬编码中文拒绝", effect: "拒绝本次绑定", recommended: false },
        ],
        terms: [],
        allow_free_text: false,
        fallback_used: false,
      },
    }),
    decisionView({
      id: "dec_prompt_unpushed",
      kind: "ask",
      subject_type: "unpushed_commits",
      subject_id: "ST-266",
      item_id: "ST-266",
      question: {
        kind: "key",
        template: {
          code: "unpushed_commits",
          branch: "feat/demo",
          head_sha: "abcdef123456",
          unpushed_commits: 2,
          files_changed: 3,
          insertions: 42,
          deletions: 7,
        },
      },
      options: ["open_pr", "discard"],
      requested_by: "dev",
      created: now - 19_000,
      card: {
        title: "分支有未推送提交？",
        impact: "选择推送开 PR 或丢弃。",
        body: "- **分支**：feat/demo",
        sources: [],
        options: [
          { id: "open_pr", label: "open_pr", effect: "推送并创建 PR", recommended: true },
          { id: "discard", label: "丢弃提交", effect: "放弃未推送改动", recommended: false },
        ],
        terms: [],
        allow_free_text: true,
        fallback_used: false,
      },
    }),
    decisionView({
      id: "dec_trunc_handoff",
      kind: "ask",
      subject_type: "chan_message",
      subject_id: "cm_trunc",
      item_id: "ST-267",
      space_id: "sp_ops",
      question: { kind: "raw", text: fullHandoffQuestion },
      draft: "好的，今晚九点执行发布。",
      options: ["send_draft", "instruct", "done"],
      requested_by: "steve",
      created: now - 18_000,
      card: {
        title: "「运维群」里 Alice 找你…？",
        impact: "选择后按你的方式回复群聊消息。",
        body: "- 截断测试",
        sources: [],
        options: [
          { id: "send_draft", label: "发这条草稿", effect: "发出拟定回复", recommended: true },
          { id: "instruct", label: "按我的话回", effect: "按补充说明重写", recommended: false },
          { id: "done", label: "不用处理", effect: "仅保留记录", recommended: false },
        ],
        terms: [],
        allow_free_text: true,
        fallback_used: false,
      },
    }),
    decisionView({
      id: "dec_trunc_mem",
      kind: "confirm",
      subject_type: "mem",
      subject_id: "mem_trunc",
      item_id: "ST-267",
      question: { kind: "raw", text: fullMemQuestion },
      draft: "为什么值得保留：长期对外沟通规则",
      options: ["yes", "no"],
      requested_by: "steve",
      created: now - 17_000,
      card: {
        title: "记下这条长期记忆？",
        impact: "同意后写入长期记忆档案。",
        body: "",
        sources: [],
        options: [
          { id: "yes", label: "确认记住", effect: "写入长期档案", recommended: true },
          { id: "no", label: "不用", effect: "忽略该候选", recommended: false },
        ],
        terms: [],
        allow_free_text: false,
        fallback_used: false,
      },
    }),
    decisionView({
      id: "dec_trunc_tool",
      kind: "approve",
      subject_type: "tool_call",
      subject_id: "tc_trunc",
      item_id: "ST-267",
      session_id: "sess_tool",
      question: { kind: "raw", text: `允许执行：${fullToolCommand}` },
      draft: "{\"command\":\"cargo test\"}",
      options: ["once_1|允许一次|allow_once", "deny|拒绝|reject"],
      requested_by: "dev",
      created: now - 16_000,
      card: {
        title: "允许执行：cargo test…？",
        impact: "同意后运行该测试命令。",
        body: "",
        sources: [],
        options: [
          { id: "once_1", label: "允许一次", effect: "仅允许本次执行", recommended: true },
          { id: "deny", label: "拒绝执行", effect: "阻止本次调用", recommended: false },
        ],
        terms: [],
        allow_free_text: false,
        fallback_used: false,
      },
    }),
    decisionView({
      id: "dec_accept_null_bot",
      kind: "accept",
      subject_type: "item",
      subject_id: "ST-268",
      item_id: "ST-268",
      question: { kind: "raw", text: "验收这次改动？" },
      options: ["pass", "rework"],
      requested_by: "dev",
      created: now - 15_000,
      card: {
        title: "验收这次改动？",
        impact: "通过后结束本轮事项。",
        body: "- 已完成验证",
        sources: [],
        options: [
          { id: "pass", label: "验收通过", effect: "完成并关闭事项", recommended: true },
          { id: "rework", label: "退回返工", effect: "打回继续修改", recommended: false },
        ],
        terms: [],
        allow_free_text: true,
        fallback_used: false,
      },
    }),
  ])
  const recentResolved = Date.now() - 5_000
  seedDecisionViews([
    decisionView({
      id: "dec_done_key",
      kind: "propose",
      subject_type: "project_node_binding_proposal",
      subject_id: "bind_done",
      item_id: "ST-266",
      status: "resolved",
      resolved: recentResolved,
      result: { choice: "confirm" },
      question: {
        kind: "key",
        template: {
          code: "project_node_binding_proposal",
          project_id: "proj_1",
          project_name: "steve",
          node_id: "node_1",
          node_name: "mac-mini",
          mode: "directory",
          path: "/srv/steve",
        },
      },
      options: ["confirm", "reject"],
      card: {
        title: "硬编码中文已处理标题？",
        impact: "已处理",
        body: "",
        sources: [],
        options: [
          { id: "confirm", label: "验证并绑定", effect: "已绑定", recommended: true },
        ],
        terms: [],
        allow_free_text: false,
        fallback_used: false,
      },
    }),
    decisionView({
      id: "dec_done_ask",
      kind: "ask",
      subject_type: "question",
      subject_id: "sess_done",
      item_id: "ST-261",
      status: "resolved",
      resolved: recentResolved + 1_000,
      result: { answer: "default_env" },
      question: { kind: "raw", text: "浏览器并发上限？" },
      options: ["default_env", "config_file"],
      card: {
        title: "浏览器并发上限？",
        impact: "已选择",
        body: "",
        sources: [],
        options: [
          { id: "default_env", label: "默认 4 核并支持环境变量", effect: "自动适配", recommended: true },
        ],
        terms: [],
        allow_free_text: true,
        fallback_used: false,
      },
    }),
  ])
  ;(window as unknown as { __doneSummary?: () => Array<{ decision: string; q: string; choice: string }> }).__doneSummary =
    () => done().map((d) => ({ decision: d.decision, q: d.q, choice: d.choice }))
} else {
  seedDecisionViews(decisions)
}

const calls: unknown[] = ((window as unknown as { __calls?: unknown[] }).__calls = [])
api.decide = async (id, choice, text) => {
  calls.push({ id, choice, text })
  const match = decisions.find((d) => d.id === id)
  return fixtureDecisionAnswer({
    id,
    kind: match?.kind ?? "approve",
    subject_type: match?.subject_type ?? "item",
    result: { choice },
  })
}
api.item = async (id) => fixtureItemDetail({ id })

function App() {
  useStore()
  const cards = includeRegressions ? openDecisions().map((d) => decisionCard(d)) : pendingCards()
  return (
    <TooltipProvider>
      <SidebarProvider>
        <main className="mx-auto flex w-full max-w-[640px] flex-col gap-4 px-4 py-6">
          {cards.map(({ i, w }) => (
            <DecisionCard key={`${i.id}:${w.decision}`} i={i} w={w} />
          ))}
        </main>
        <Toaster />
      </SidebarProvider>
    </TooltipProvider>
  )
}

void mountFixture(<App />, { lang })
