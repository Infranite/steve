import { createRoot } from "react-dom/client"
import "../../src/index.css"
import { ChannelsRoute } from "../../src/channels/channels"
import { IntegrationsRoute } from "../../src/integrations/index"
import { SidebarProvider } from "../../src/components/ui/sidebar"
import { hubSubs, st, useStore } from "../../src/store"

window.addEventListener("fixture-hub-event", (e) => {
  const ev = (e as CustomEvent<Record<string, unknown>>).detail
  hubSubs.forEach((f) => f({ rev: 1, ws: st.workspace?.id ?? "default", ...ev } as never))
})

/* `?view=list|space|account|integrations|provider` (`&id=` the account, default conn_me, or the provider, default mail; and `&dark`): the real pages over the mocked API of comm-pages.browser.mjs */
document.documentElement.classList.toggle("dark", location.search.includes("dark"))
const view = new URLSearchParams(location.search).get("view") ?? "list"
function Fixture() {
  useStore()
  const page = view === "space" ? <ChannelsRoute b="space" id="sp_ops" /> : view === "account" ? <ChannelsRoute b="acc" id={new URLSearchParams(location.search).get("id") ?? "conn_me"} /> : view === "integrations" ? <IntegrationsRoute /> : view === "provider" ? <IntegrationsRoute id={new URLSearchParams(location.search).get("id") ?? "mail"} /> : <ChannelsRoute />
  return <SidebarProvider><main style={{ width: "100%", minWidth: 0 }}>{page}</main></SidebarProvider>
}
createRoot(document.getElementById("root")!).render(<Fixture />)
