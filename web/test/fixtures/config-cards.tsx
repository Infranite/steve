import { seedMessages } from "./view-data"
import { createRoot } from "react-dom/client"
import "../../src/index.css"
import type { ConversationMessage } from "../../src/api"
import { ChatView } from "../../src/chat-view"
import { SidebarProvider } from "../../src/components/ui/sidebar"
import { st, useStore, type Bot } from "../../src/store"

/* 对话里的配置改动卡片：一句话起草多处，其中一处已应用（状态来自消息的 cfg_state） */
document.documentElement.classList.toggle("dark", matchMedia("(prefers-color-scheme: dark)").matches)
const now = Date.now()
const params = new URLSearchParams(location.search)
const mainScenario = params.get("main") === "1"
const wsScopeScenario = params.get("a14") === "1"
const sharedSettingsScenario = params.get("a5") === "1"
const meUserId = params.get("me") ?? "usr_alice"
const wsRole = params.get("wsRole") ?? "owner"
const ws = { id: "default", name: "默认", description: "", item_prefix: "ST", sort: 0, created: 0, role: wsRole }
st.workspace = ws
st.workspaces = [ws]
st.me = { user_id: meUserId, name: "User", login: meUserId, role: params.get("owner") !== "0" ? "owner" : "member" }
const quiet = { id: "chg_quiet", title: "设置 · 通知", target: { kind: "settings", id: "notify" }, href: "#/settings/notify", created_by: "usr_alice", changes: [{ label: "免打扰", from: "23:00 – 08:00", to: "22:00 – 09:00" }, { label: "每天汇报", from: "08:30", to: "09:00" }] }
const dev = { id: "chg_dev", title: "Steve 开发 Bot 的设置", target: { kind: "bot", id: "dev" }, href: "#/bots/dev", created_by: "usr_alice", changes: [{ label: "思考强度", from: "默认", to: "high" }, { label: "交付验收", from: "跟随全局", to: "自动验收" }] }
const backup = { id: "chg_backup", title: "设置 · 数据", target: { kind: "settings", id: "data" }, href: "#/settings/retention", created_by: "usr_alice", changes: [{ label: "自动备份", from: "关", to: "每天 03:00" }] }
const steveModelDraft = { id: "chg_steve_model_draft", title: "Steve 的设置", target: { kind: "bot", id: "steve" }, href: "#/bots/steve", created_by: "usr_alice", changes: [{ label: "执行器", from: "claude-code", to: "codex" }, { label: "模型", from: "claude-opus-5-5", to: "gpt-5.4" }], patch: { harness: "codex", model: "gpt-5.4" } }
const steveModelApplied = { id: "chg_steve_model_applied", title: "Steve 的设置", target: { kind: "bot", id: "steve" }, href: "#/bots/steve", created_by: "usr_alice", changes: [{ label: "思考强度", from: "低", to: "高" }], patch: { reasoning_effort: "high" } }
const stevePersonaDraft = { id: "chg_steve_persona_draft", title: "Steve 的设置", target: { kind: "bot", id: "steve" }, href: "#/bots/steve", created_by: "usr_alice", changes: [{ label: "说话风格", from: "沉稳清晰", to: "简明直接" }], patch: { persona: "简明直接" } }
const devModelDraft = { id: "chg_dev_model_draft", title: "开发 Bot 的设置", target: { kind: "bot", id: "dev" }, href: "#/bots/dev", created_by: "usr_alice", changes: [{ label: "执行器", from: "claude-code", to: "codex" }], patch: { harness: "codex" } }
const modelsDraftByOther = { id: "chg_models_draft_other", title: "设置 · 模型", target: { kind: "models" }, href: "#/settings/models", created_by: "usr_bob", changes: [{ label: "对话回答 · 由谁来做", from: "跟随", to: "Codex" }], patch: { purposes: { chat: { harness: "codex", models: [], effort: null } } } }
const modelsApplied = { id: "chg_models_applied", title: "设置 · 模型", target: { kind: "models" }, href: "#/settings/models", created_by: "usr_bob", changes: [{ label: "研究 · 由谁来做", from: "跟随", to: "Codex" }], patch: { purposes: { research: { harness: "codex", models: [], effort: null } } } }
const ownDraft = { id: "chg_own_draft", title: "开发 Bot 的设置", target: { kind: "bot", id: "dev" }, href: "#/bots/dev", created_by: "usr_carol", changes: [{ label: "说话风格", from: "直接", to: "沉稳" }], patch: { persona: "沉稳" } }
const sentinelDraft = { id: "chg_sentinel_draft", title: "开发 Bot 的设置", target: { kind: "bot", id: "dev" }, href: "#/bots/dev", created_by: "me", changes: [{ label: "备注", from: "研发", to: "前端" }], patch: { role: "前端" } }
const awayDraftOwn = { id: "chg_away_draft", title: "设置 · 通用", target: { kind: "settings", id: "general" }, href: "#/settings/general", created_by: "usr_carol", changes: [{ label: "离开期间汇报", from: "4 小时", to: "8 小时" }], patch: { awayH: "8" } }
const awayApplied = { id: "chg_away_applied", title: "设置 · 通用", target: { kind: "settings", id: "general" }, href: "#/settings/general", created_by: "usr_bob", changes: [{ label: "离开期间汇报", from: "4 小时", to: "2 小时" }], patch: { awayH: "2" } }
const quietApplied = { id: "chg_quiet_applied", title: "设置 · 通知", target: { kind: "settings", id: "notify" }, href: "#/settings/notify", created_by: "usr_bob", changes: [{ label: "免打扰", from: "23:00 – 08:00", to: "22:00 – 09:00" }], patch: { quiet: "22:00 – 09:00" } }
const noExecutorDraftOwn = { id: "chg_no_exec_draft", title: "设置 · 事项", target: { kind: "settings", id: "items" }, href: "#/settings/items", created_by: "usr_carol", changes: [{ label: "无人可接时", from: "问我", to: "Steve 自己做" }], patch: { noExecutor: "steve" } }
const depsAfterDraft = { id: "chg_deps_after_draft", title: "设置 · 事项", target: { kind: "settings", id: "items" }, href: "#/settings/items", created_by: "usr_carol", changes: [{ label: "前置完成后", from: "自动开始", to: "提醒我开始" }], patch: { depsAfter: "提醒我开始" } }
const raw = (id: string, text: string, meta: Record<string, unknown>): ConversationMessage => ({ id, author: "steve", text, item_id: null, created: now, meta })
const steve: Bot = { id: "steve", main: true, n: "Steve", a: "", role: "你的助手", pers: "", pro: 1, h: "Codex", harness: "codex", m: "", model: null, on: true, acc: "manual", ws: "", project: null, perm: "", permMode: "auto", rule: "", prompt: null, routines: [], hue: "", color: "#8b9eac", round: 60, workspaces: [] }
const devBot: Bot = { id: "dev", main: false, n: "开发", a: "", role: "研发", pers: "", pro: 1, h: "Claude Code", harness: "claude-code", m: "", model: null, on: true, acc: "manual", ws: "", project: null, perm: "", permMode: "auto", rule: "", prompt: null, routines: [], hue: "", color: "#3b82f6", round: 60, workspaces: [] }
st.bots = { steve, dev: devBot }
st.owner = params.get("owner") !== "0"
seedMessages(
  sharedSettingsScenario
    ? [
        { id: "ask_a5", k: "me", t: "测试共享工作空间开关草稿权限", created: now - 60000 },
        raw("cfg_a5", "这是共享设置权限卡片：", {
          proposals: [awayDraftOwn, awayApplied, quietApplied, depsAfterDraft, noExecutorDraftOwn],
          cfg_state: { chg_away_applied: "applied", chg_quiet_applied: "applied" },
        }),
      ]
    : wsScopeScenario
    ? [
        { id: "ask_a14", k: "me", t: "测试模型配置和放弃草稿权限", created: now - 60000 },
        raw("cfg_a14", "这是工作空间与草稿权限卡片：", {
          proposals: [modelsDraftByOther, modelsApplied, ownDraft, sentinelDraft],
          cfg_state: { chg_models_applied: "applied" },
        }),
      ]
    : mainScenario
    ? [
        { id: "ask", k: "me", t: "把 Steve 切到 Codex / gpt-5.4，语气改简明；顺便把开发 Bot 也切到 Codex", created: now - 60000 },
        raw("cfg", "这是配置改动，我起草好了 4 处，确认后分别应用：", {
          proposals: [steveModelDraft, steveModelApplied, stevePersonaDraft, devModelDraft],
          cfg_state: { chg_steve_model_applied: "applied" },
        }),
      ]
    : [
        { id: "ask", k: "me", t: "免打扰改成 22 点到 9 点，每天 9 点汇报；开发 Bot 思考强度调到 high、自动验收；再开每天自动备份", created: now - 60000 },
        raw("cfg", "这是配置改动，我起草好了 3 处，确认后分别应用：", { proposals: [quiet, dev, backup], cfg_state: { chg_backup: "applied" } }),
        { id: "q", k: "me", t: "现在免打扰是几点？", created: now - 20000 },
        { id: "now", k: "steve", t: "「设置 · 通知」现在是：\n- 免打扰：23:00 – 08:00\n- 每天汇报：08:30\n\n要改的话直接说改成什么，我起草好给你确认。", created: now - 10000 },
      ],
)
function Fixture() {
  useStore()
  return <SidebarProvider><main style={{ height: "100dvh", width: "100%", minWidth: 0 }}><ChatView /></main></SidebarProvider>
}
createRoot(document.getElementById("root")!).render(<Fixture />)
