import { createRoot } from "react-dom/client"
import "../../src/index.css"
import { Toaster } from "@/components/ui/toaster"
import { api } from "../../src/api"
import { st, useStore, type Item, type Wait } from "../../src/store"
import { DecisionCard } from "../../src/thread/decision-card"
import { fixtureDecisionAnswer, fixtureItem, fixtureItemDetail, fixtureWait, seedItems } from "./view-data"

const q = new URLSearchParams(location.search)
document.documentElement.classList.toggle("dark", q.has("dark"))

const ask1: Wait = fixtureWait({
  type: "ask",
  subject: "item",
  decision: "dec_md_list",
  q: "开工前请确认以下三步顺序：\n\n1. 先修前端提问卡 Markdown 渲染\n2. 再补齐 Playwright 回归测试\n3. 最后提交 Draft PR 等 CI 变绿",
  options: ["按顺序执行", "只修前端渲染"],
  opts: ["按顺序执行", "只修前端渲染"],
})

const ask2: Wait = fixtureWait({
  type: "ask",
  subject: "item",
  decision: "dec_md_code",
  q: "三仓核查结论：**无需改动网关和主仓**，改动全部落在 `steve-extensions` 的 `plugins/mod.rs:658-663`。\n\n```ts\nexport const ready = true\n```",
  options: ["确认边界", "重新核查"],
  opts: ["确认边界", "重新核查"],
})

const ask3: Wait = fixtureWait({
  type: "ask",
  subject: "item",
  decision: "dec_md_paras",
  q: "第一段结论说明。\n同段第二行保留换行。\n\n第二段说明风险与回滚方式。\n\n第三段请拍板最终方案。",
  options: ["采用方案 A", "采用方案 B", "暂缓处理"],
  opts: ["采用方案 A", "采用方案 B", "暂缓处理"],
})

const items: Item[] = [
  fixtureItem({ id: "ST-101", t: "提问卡列表渲染", st: "wait", project: "", wait: ask1, waits: [ask1] }),
  fixtureItem({ id: "ST-102", t: "提问卡代码与加粗", st: "wait", project: "", wait: ask2, waits: [ask2] }),
  fixtureItem({ id: "ST-103", t: "提问卡多段换行", st: "wait", project: "", wait: ask3, waits: [ask3] }),
]

st.ready = true
seedItems(items)

const calls: unknown[] = (window.__calls = [])
api.decide = async (id, choice, text) => {
  calls.push({ id, choice, text })
  return fixtureDecisionAnswer({ id, kind: "ask", subject_type: "item", result: { choice } })
}
api.item = async (id) => fixtureItemDetail({ id })

function App() {
  useStore()
  return (
    <main className="mx-auto flex max-w-[640px] flex-col gap-4 px-4 py-6">
      {items.map((item) => (
        <DecisionCard key={item.id} i={item} w={item.wait!} />
      ))}
      <Toaster />
    </main>
  )
}

createRoot(document.getElementById("root")!).render(<App />)
