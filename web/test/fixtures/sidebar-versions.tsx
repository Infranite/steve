import { createRoot } from "react-dom/client"
import "../../src/index.css"
import { SidebarProvider } from "../../src/components/ui/sidebar"
import { st, useStore } from "../../src/store"
import { Sidebar } from "../../src/shell"
document.documentElement.classList.toggle("dark", matchMedia("(prefers-color-scheme: dark)").matches)
/* the Hub runs another build than this page: both are named at the bottom of the sidebar (ST-21) */
const q = new URLSearchParams(location.search)
st.ready = true
st.version = q.get("hub") ?? "0.2.53"
st.buildChannel = q.get("channel") || null
st.buildCommit = q.get("commit") || null
if (q.get("web")) st.webVersion = q.get("web")!
if (q.get("update")) st.update = { version: q.get("update")!, owner: true }
// Non-chat views default to expanded desktop sidebar; verify expanded contract on "items".
function App() { useStore(); return <SidebarProvider><Sidebar route="items" /><main className="w-full p-6">正文</main></SidebarProvider> }
createRoot(document.getElementById("root")!).render(<App />)
