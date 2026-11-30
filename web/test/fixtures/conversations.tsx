import { StrictMode, useEffect, useState } from "react"
import { createRoot } from "react-dom/client"
import "../../src/index.css"
import ImPage from "../../src/channels/im"
import { SidebarProvider } from "../../src/components/ui/sidebar"
import { hubSubs, st } from "../../src/store"
import { fixtureWorkspace } from "./view-data"
/* the IM page (#706) as the router mounts it: #/c/<space> one chat beside its list, else the list of every account's chats */
window.addEventListener("fixture-hub-event", (e) => {
  const ev = (e as CustomEvent<Record<string, unknown>>).detail
  hubSubs.forEach((f) => f({ rev: 1, ws: st.workspace?.id ?? "default", ...ev } as never))
})
function Fixture() {
  const [hash, setHash] = useState(location.hash)
  useEffect(() => { const sync = () => setHash(location.hash); window.addEventListener("hashchange", sync); return () => window.removeEventListener("hashchange", sync) }, [])
  const [scope, setScope] = useState("ws-a")
  useEffect(() => { const change = () => { st.workspace = fixtureWorkspace({ ...st.workspace, id: "ws-b" }); setScope("ws-b") }; window.addEventListener("fixture-workspace", change); return () => window.removeEventListener("fixture-workspace", change) }, [])
  const c = /^#\/c\/(.+)$/.exec(hash)
  const im = /^#\/im(?:\/(.*))?$/.exec(hash)
  return <SidebarProvider><main style={{ height: "100dvh", width: "100%", minWidth: 0 }}>
    <ImPage key={scope} space={c ? decodeURIComponent(c[1]) : undefined} connection={im ? decodeURIComponent(im[1] ?? "") : undefined} />
  </main></SidebarProvider>
}
createRoot(document.getElementById("root")!).render(<StrictMode><Fixture /></StrictMode>)
