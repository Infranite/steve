import { seedItems } from "./view-data"
/* 设置的几个窗格（工作空间、数据、通知）：真实的 SettingsView，接口由浏览器测试拦截。?theme=dark 切深色。
 * window.__land(patch) stands in for the state refresh a save starts: it puts new Hub values into the store. */
import { StrictMode, useEffect, useState } from "react"
import { mountFixture } from "./mount"
import "../../src/index.css"
import type { RWorkspace } from "../../src/api"
import { AccountsRoute } from "../../src/accounts/index"
import { TooltipProvider } from "../../src/components/ui/tooltip"
import { SidebarProvider } from "../../src/components/ui/sidebar"
import { GitHubView } from "../../src/github/index"
import { SettingsView } from "../../src/manage"
import { ProfileSettingsPane } from "../../src/profile-settings"
import { VaultRoute } from "../../src/vault/index"
import { PasskeysSection } from "../../src/vault/settings"
import { emit, hubSubs, st, useStore } from "../../src/store"

window.addEventListener("fixture-hub-event", (e) => {
  const ev = (e as CustomEvent<Record<string, unknown>>).detail
  hubSubs.forEach((f) => f({ rev: 1, ws: st.workspace?.id ?? "default", ...ev } as never))
})

const params = new URLSearchParams(location.search)
if (params.get("theme") === "dark") document.documentElement.classList.add("dark")
const ws: RWorkspace = { id: "ws_1", name: "Steve", description: "开源智能体枢纽", item_prefix: "ST", sort: 0, created: 0, role: params.get("role") ?? "owner" }
st.workspace = ws
st.workspaces = [ws]
st.owner = params.get("owner") !== "0"
st.settings = { digestAt: "09:00", quiet: "off" }
st.prefix = "ST"
seedItems([{ id: "ST-43", t: "Fixture", st: "run", b: "dev" }])
window.__land = (p) => {
  if (p.workspace) { st.workspace = { ...st.workspace!, ...p.workspace }; st.workspaces = [st.workspace] }
  if (p.settings) st.settings = { ...st.settings, ...p.settings }
  emit()
}
function Fixture() {
  useStore()
  const [hash, setHash] = useState(location.hash || "#/settings/workspace")
  useEffect(() => {
    const onHash = () => setHash(location.hash || "#/settings/workspace")
    window.addEventListener("hashchange", onHash)
    return () => window.removeEventListener("hashchange", onHash)
  }, [])
  const clean = hash.replace(/^#\/?/, "").split("?")[0]
  const parts = clean.split("/")
  const view =
    parts[0] === "profile" ? <ProfileSettingsPane /> :
    parts[0] === "settings" && parts[1] === "connections" && parts[2] === "accounts" ? <AccountsRoute route={hash} id={parts[3]} /> :
    parts[0] === "settings" && parts[1] === "connections" && parts[2] === "github" ? <GitHubView repo={parts[3]} /> :
    parts[0] === "settings" && parts[1] === "vault" && parts[2] ? <VaultRoute id={parts[2]} /> :
    parts[0] === "passkeys" ? <PasskeysSection /> :
    <SettingsView />
  return <SidebarProvider><main style={{ width: "100%", minWidth: 0 }}>{view}</main></SidebarProvider>
}
void mountFixture(<StrictMode><TooltipProvider delay={0}><Fixture /></TooltipProvider></StrictMode>)
