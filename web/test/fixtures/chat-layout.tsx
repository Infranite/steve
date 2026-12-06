import { setSpaceLive, spaceLive, updateChat } from "../../src/data/live"
import { reduceSpaceLiveState, type ChannelWorkLiveEvent } from "../../src/channels/live-state"
import { fixtureItem, fixtureWorkspace, seedDecisions, seedItems, seedMessages } from "./view-data"
import { useEffect, useRef, useState } from "react"
import { createRoot } from "react-dom/client"
import "../../src/index.css"
import { ChatView } from "../../src/chat-view"
import ImPage from "../../src/channels/im"
import { parseImRouteSegment } from "../../src/channels/conversation-link"
import { SidebarProvider } from "../../src/components/ui/sidebar"
import { st, emit, useStore, hubSubs, type Msg, type Bot, type Item, type Wait } from "../../src/store"

document.documentElement.classList.toggle("dark", matchMedia("(prefers-color-scheme: dark)").matches)
const now = Date.now()
const short: Msg[] = [
  { id: "hello", k: "me", t: "在吗", created: now - 180000 },
  { id: "hi", k: "steve", t: "在的。有什么需要我处理？", created: now - 170000 },
  { id: "request", k: "me", t: "帮我把对话页面整理得清晰一些，长回复也要好读。", created: now - 120000 },
  { id: "answer", k: "steve", t: "可以。我会整理消息层级、阅读间距和输入区，让每一轮对话更容易浏览。", created: now - 100000,
    steps: { tools: [], ms: 1800, route: { kind: "answer", title: "", bot: "steve", project: null, tags: [], newTags: [], why: "整理对话页的视觉层级和阅读体验", model: null, fallback: false, ms: 200 } } },
]
const long: Msg = { id: "long", k: "steve", created: now, replyTo: "request", t: "已整理好页面的视觉方案。\n\n### 这次调整\n\n- **消息层级**：正文、思考和引用分开呈现。\n- **阅读体验**：长回复保持舒适的行宽，手机上自然换行。\n- **输入区**：保留草稿、事项引用和停止生成。\n- **“执行中”没有具体活动。**看不到当前执行者。\n\n```ts\nconst conversation = { message: \"这是一段用于验证窄屏代码滚动的较长内容\", status: \"ready\" }\n```\n\n| 区域 | 调整 |\n| --- | --- |\n| 顶栏 | 固定高度 |\n| 消息 | 统一阅读栏 |\n\n下一步可以在浅色和深色主题中检查效果。" }
const steve: Bot = { id: "steve", main: true, n: "Steve", a: "", role: "你的助手", pers: "", pro: 1, h: "Codex", harness: "codex", m: "", model: null, on: true, acc: "manual", ws: "", project: null, perm: "", permMode: "auto", rule: "", prompt: null, routines: [], hue: "", color: "#8b9eac", round: 60, workspaces: [] }
const dev: Bot = { ...steve, id: "dev", main: false, n: "Steve 开发 Bot" }
st.bots = { steve, dev }
const item = (id: string, t: string, s: Item["st"]): Item => fixtureItem({ id, t, b: "dev", st: s, ws: "", acc: "", progress: "定位外层进度条与 Bot 执行过程两处状态摘要的渲染代码", plan: [["定位渲染代码", 1], ["统一计时来源", 0]], created: now, updated: now })
seedItems([item("ST-47", "思考摘要不再堆叠“没有读文件”", "done"), item("ST-48", "执行进度只显示一处，计时统一", "run")])
const url = "https://github.com/Infranite/steve/actions/runs/41851954210/job/118000000000?pr=48&check_suite_focus=true"
/* what a busy conversation carries: item cards, flow-back updates, a notice, an offer and a long unbroken link */
const rich: Msg[] = [...short,
  { id: "card", k: "steve", t: "交给开发 Bot 处理。", item: "ST-47", created: now - 90000, card: { item: "ST-47", state: "done", delivery: { text: "构建记录：" + url, at: now - 60000 }, released: { version: "v0.2.29", at: now - 50000 } } },
  { id: "upd", k: "steve", t: "ST-48 有进展。", item: "ST-48", created: now - 40000, updates: [{ kind: "reply", item: "ST-48", text: "ST-48 · Steve 开发 Bot · 定位外层进度条与 Bot 执行过程两处状态摘要的渲染代码 " + url }] },
  { id: "note", k: "steve", t: "ST-48 的 Release 构建失败：" + url, item: "ST-48", created: now - 30000, notice: { kind: "build", level: "error", ref: "n1" } },
  { id: "offer", k: "steve", t: "路径 `hub-rs/crates/steve-store/migrations/../../../web/src/components/ui/message-scroller.tsx` 里没有用到。", created: now - 20000, offers: [{ id: "o1", title: "把对话页里没用到的消息滚动组件和它的样式一起删掉，顺便整理滚动条", goal: "", state: "open" }] },
]
/* quoting the long reply: the quote line shows its words, not its Markdown */
/* (a quote of the message right above is not shown: one message sits between them) */
const between: Msg = { id: "between", k: "me", created: now + 500, t: "我先看看" }
const quoted: Msg = { id: "quoted", k: "me", created: now + 1000, replyTo: "long", t: "好" }
seedMessages(location.search.includes("empty") ? [] : location.search.includes("long") ? [...short, long, between, quoted] : location.search.includes("rich") ? rich : short)
let replies = 0
window.addEventListener("fixture-reply", () => { replies++; seedMessages([{ id: "reply-" + replies, k: "steve", created: Date.now(), t: "新到的一条回复。\n\n- 第一点\n- 第二点\n- 第三点" }], false) })
window.addEventListener("fixture-thinking", () => { seedMessages(short); updateChat({ thinking: true, phase: "answer" }) })
function Fixture() {
  useStore()
  const [conv, setConv] = useState(new URLSearchParams(location.search).get("conv") ?? undefined)
  const convRef = useRef(conv)
  convRef.current = conv
  useEffect(() => {
    const refresh = () => hubSubs.forEach(f => f({
      rev: 1, type: "chan_message", id: "fixture",
      space_id: convRef.current?.replace(/^chan:/, "") || "sp1",
      ws: st.workspace?.id ?? "default",
    }))
    const switchScope = (e: Event) => {
      st.workspace = fixtureWorkspace({ ...st.workspace, id: (e as CustomEvent<string>).detail })
      emit()
    }
    const switchConv = (e: Event) => setConv((e as CustomEvent<string>).detail)
    const seedOpenDecisions = (e: Event) => seedDecisions((e as CustomEvent<Wait[]>).detail)
    window.addEventListener("fixture-refresh", refresh)
    window.addEventListener("fixture-scope", switchScope)
    window.addEventListener("fixture-conversation", switchConv)
    window.addEventListener("fixture-seed-decisions", seedOpenDecisions)
    return () => { window.removeEventListener("fixture-refresh", refresh); window.removeEventListener("fixture-scope", switchScope); window.removeEventListener("fixture-conversation", switchConv); window.removeEventListener("fixture-seed-decisions", seedOpenDecisions) }
  }, [])
  /* a channel's page follows its own links (#/c/<space>, #/im, #/im/<connection>) without remounting */
  const [hash, setHash] = useState(location.hash)
  useEffect(() => { const sync = () => setHash(location.hash); window.addEventListener("hashchange", sync); return () => window.removeEventListener("hashchange", sync) }, [])
  const c = /^#\/c\/(.+)$/.exec(hash)
  const im = /^#\/im(?:\/(.*))?$/.exec(hash)
  const searchFocus = new URLSearchParams(location.search).get("m") ?? undefined
  const parsedC = c ? parseImRouteSegment(c[1]) : null
  const page = parsedC ? <ImPage space={parsedC.space} focusMessage={parsedC.messageId} />
    : im ? <ImPage connection={decodeURIComponent(im[1] ?? "")} />
    : conv ? <ImPage space={conv} focusMessage={searchFocus} /> : <ChatView />
  return <SidebarProvider><main style={{ height: "100dvh", width: "100%", minWidth: 0 }}>{page}</main></SidebarProvider>
}
createRoot(document.getElementById("root")!).render(<Fixture />)

/* Authoritative chat phases for Thinking State regression. No model request is made by these events. */
window.addEventListener("fixture-thinking-stage", (event) => {
  const stage = (event as CustomEvent<string>).detail
  const t0 = Date.now() - 5000
  updateChat({ live: null, draft: null, thinking: true, thinkingStartedAt: t0, thinkingAt: Date.now(), phase: "route" })
  seedMessages(short.slice(0, 3))
  const reasoning = Array.from({length:12}, (_,i) => `第 ${i+1} 步：核对实际模型与工具事件，保留来源、失败和已执行的步骤。`).join("\n\n")
  if (stage === "thought") updateChat({ draft: { mid:"request",text:"",thought:reasoning,t0 } })
  if (stage === "steve-gap") {
    updateChat({
      phase: "research",
      live: {
        mid: "request",
        run: "fixture-research",
        startedAt: t0,
        at: Date.now(),
        stage: "calling_tool",
        plan: [{ content: "定位计时归零问题", status: "completed" }, { content: "验证长分析过程透出", status: "in_progress" }],
        tools: [{ name: "Read", brief: "src/app.ts", description: "读取主入口文件", kind: "read", ok: true, ms: 320, excerpt: "export function App() {}" }],
        now: { name: "steve_items_search", brief: "ST-226", description: "查询事项上下文", kind: "steve", startedAt: Date.now() - 1000 },
        subtasks: [{ id: "sub-1", origin: "subagent", status: "running", title: "扫描后端事件链路", actor: "Explore", progress: "正在检查 research.rs", started_at: Date.now() - 2000 }],
      },
    })
  }
  if (stage === "research" || stage === "research-update") {
    const live: NonNullable<Parameters<typeof updateChat>[0]["live"]> = {
      mid:"request", run:"fixture-research", startedAt:t0, at: Date.now(),
      plan: [{ content: "定位计时归零问题", status: "completed" }, { content: "验证长分析过程透出", status: "in_progress" }],
      tools:[
        {name:"Read",brief:"src/app.ts",description:"读取主入口文件",kind:"read",ok:true,ms:180,excerpt:"export function App() {}"},
        {name:"Read",brief:"src/config.ts",kind:"read",ok:true,ms:90}
      ],
      now:{name:"Grep",brief:"model settings",description:"搜索模型配置定义",kind:"search",startedAt:Date.now()-1000},
      subtasks:[{id:"sub-1",origin:"subagent",status:"running",title:"扫描后端事件链路",actor:"Explore",progress:"正在检查 research.rs",started_at:Date.now()-2000}],
    }
    if (stage === "research-update") {
      live.tools.push({name:"Grep",brief:"model settings",description:"搜索模型配置定义",kind:"search",ok:true,ms:120});
      live.now={name:"Bash",brief:"npm run check",description:"执行前端类型检查",kind:"exec",startedAt:Date.now()-500}
    }
    updateChat({ phase: "research", live })
  }
  if (stage === "reply") { updateChat({ phase: "answer", draft: {mid:"request",thought:reasoning,text:"核对完成，正在生成回答。",t0} }) }
  if (["complete","failure","stopped"].includes(stage)) {
    updateChat({ thinking: false, thinkingStartedAt: undefined, thinkingAt: undefined })
    seedMessages([...short.slice(0,3), {id:"thinking-result",k:"steve",origin:"request",created:Date.now(),t:stage==="failure"?"模型服务暂时不可用。":"已核对。",stopped:stage==="stopped"||undefined,
      ...(stage==="stopped"?{}:{steps:{route:{kind:"research",title:"",bot:"steve",project:null,tags:[],newTags:[],why:"核对模型配置",model:"fixture-model",fallback:false,ms:200},
        answer:{thought:reasoning,model:"fixture-model",ms:5000,failed:stage==="failure"},
        research:{run:"fixture-research",model:"fixture-model",ms:28000,turns:2,tools:3,stopped:stage==="failure"?"failed":undefined},
        tools:[{name:"Read",kind:"read",description:"读取主入口文件",args:{brief:"src/app.ts"},excerpt:"export function App() {}",status:"ok",ms:20},{name:"Read",kind:"read",args:{brief:"src/config.ts"},status:"ok",ms:20},{name:"Bash",kind:"exec",args:{brief:"npm run check"},result:{records:Array.from({length:1200}, (_, i) => `output record ${i}`),end:"fixture output end"},status:"failed",error:"transport",ms:500}]}}) }])
  }
  emit()
})

window.addEventListener("fixture-space-live", (event) => {
  const { space, event: liveEv } = (event as CustomEvent<{ space: string; event: ChannelWorkLiveEvent }>).detail
  setSpaceLive(space, reduceSpaceLiveState(spaceLive(space), liveEv, Date.now()))
})
