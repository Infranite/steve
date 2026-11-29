import { StrictMode, useEffect, useState } from "react"
import { createRoot } from "react-dom/client"
import "../../src/index.css"
import ImPage from "../../src/channels/im"
import { SidebarProvider } from "../../src/components/ui/sidebar"
import { st } from "../../src/store"
import { fixtureWorkspace } from "./view-data"
/* the IM page (#706) as the router mounts it: #/c/<space> one chat beside its list, else the list of every account's chats */
function Fixture() {
  const [hash, setHash] = useState(location.hash)
  useEffect(() => { const sync = () => setHash(location.hash); window.addEventListener("hashchange", sync); return () => window.removeEventListener("hashchange", sync) }, [])
  const [scope, setScope] = useState("ws-a")
  useEffect(() => { const change = () => { st.workspace = fixtureWorkspace({ ...st.workspace, id: "ws-b" }); setScope("ws-b") }; window.addEventListener("fixture-workspace", change); return () => window.removeEventListener("fixture-workspace", change) }, [])
  const c = /^#\/c\/(.+)$/.exec(hash)
  return <SidebarProvider><main style={{ height: "100dvh", width: "100%", minWidth: 0 }}>
    {c ? <ImPage key={scope + hash} space={decodeURIComponent(c[1])} /> : <ImPage key={scope + hash} />}
  </main></SidebarProvider>
}
createRoot(document.getElementById("root")!).render(<StrictMode><Fixture /></StrictMode>)
