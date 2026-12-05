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
const quiet = { id: "chg_quiet", title: "设置 · 通知", target: { kind: "settings", id: "notify" }, href: "#/settings/notify", changes: [{ label: "免打扰", from: "23:00 – 08:00", to: "22:00 – 09:00" }, { label: "每天汇报", from: "08:30", to: "09:00" }] }
const dev = { id: "chg_dev", title: "Steve 开发 Bot 的设置", target: { kind: "bot", id: "dev" }, href: "#/bots/dev", changes: [{ label: "思考强度", from: "默认", to: "high" }, { label: "交付验收", from: "跟随全局", to: "自动验收" }] }
const backup = { id: "chg_backup", title: "设置 · 数据", target: { kind: "settings", id: "data" }, href: "#/settings/data", changes: [{ label: "自动备份", from: "关", to: "每天 03:00" }] }
const steveModelDraft = { id: "chg_steve_model_draft", title: "Steve 的设置", target: { kind: "bot", id: "steve" }, href: "#/bots/steve", changes: [{ label: "执行器", from: "claude-code", to: "codex" }, { label: "模型", from: "claude-opus-5-5", to: "gpt-5.4" }], patch: { harness: "codex", model: "gpt-5.4" } }
const steveModelApplied = { id: "chg_steve_model_applied", title: "Steve 的设置", target: { kind: "bot", id: "steve" }, href: "#/bots/steve", changes: [{ label: "思考强度", from: "低", to: "高" }], patch: { reasoning_effort: "high" } }
const stevePersonaDraft = { id: "chg_steve_persona_draft", title: "Steve 的设置", target: { kind: "bot", id: "steve" }, href: "#/bots/steve", changes: [{ label: "说话风格", from: "沉稳清晰", to: "简明直接" }], patch: { persona: "简明直接" } }
const devModelDraft = { id: "chg_dev_model_draft", title: "开发 Bot 的设置", target: { kind: "bot", id: "dev" }, href: "#/bots/dev", changes: [{ label: "执行器", from: "claude-code", to: "codex" }], patch: { harness: "codex" } }
const raw = (id: string, text: string, meta: Record<string, unknown>): ConversationMessage => ({ id, author: "steve", text, item_id: null, created: now, meta })
const steve: Bot = { id: "steve", main: true, n: "Steve", a: "", role: "你的助手", pers: "", pro: 1, h: "Codex", harness: "codex", m: "", model: null, on: true, acc: "manual", ws: "", project: null, perm: "", permMode: "auto", rule: "", prompt: null, routines: [], hue: "", color: "#8b9eac", round: 60, workspaces: [] }
const devBot: Bot = { id: "dev", main: false, n: "开发", a: "", role: "研发", pers: "", pro: 1, h: "Claude Code", harness: "claude-code", m: "", model: null, on: true, acc: "manual", ws: "", project: null, perm: "", permMode: "auto", rule: "", prompt: null, routines: [], hue: "", color: "#3b82f6", round: 60, workspaces: [] }
st.bots = { steve, dev: devBot }
st.owner = params.get("owner") !== "0"
seedMessages(
  mainScenario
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
