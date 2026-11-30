import { createRoot } from "react-dom/client"
import "../../src/index.css"
import { Toaster } from "@/components/ui/toaster"
import { SidebarProvider } from "@/components/ui/sidebar"
import { TooltipProvider } from "@/components/ui/tooltip"
import { api } from "../../src/api"
import type { DecisionView, ItemView } from "../../src/gen"
import { setLang } from "../../src/i18n"
import { pendingCards, st, useStore } from "../../src/store"
import { DecisionCard } from "../../src/thread/decision-card"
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
if (q.has("en")) void setLang("en")
else void setLang("zh-CN")

const now = Date.UTC(2026, 10, 30, 8, 30)
const mkItem = (id: string, no: number, title: string): ItemView =>
  itemView({
    id,
    no,
    title,
    state: { kind: "active" },
    bot_id: "dev",
    source: "对话",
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
seedDecisionViews(decisions)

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
  const cards = pendingCards()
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

createRoot(document.getElementById("root")!).render(<App />)
