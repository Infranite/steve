import { mountFixture } from "./mount"
import { StrictMode } from "react"
import "../../src/index.css"
import { SidebarProvider } from "../../src/components/ui/sidebar"
import { HealthSettingsPane, HubDevicesSettingsPane, MyDeviceNodeSettingsView, MyDevicesSettingsPane } from "../../src/devices"
import { setPageWorkspace } from "../../src/api"
import { st, useStore } from "../../src/store"
import { getSheet, useRoute } from "../../src/ui"
import { AddDeviceDialog } from "../../src/devices-add"
import { SettingsFallback } from "../../src/settings-shell"

setPageWorkspace("fixture-workspace")
st.owner = !location.search.includes("member")
st.version = "0.2.112"
const updateOwner = new URLSearchParams(location.search).get("updateOwner")
if (updateOwner === "true" || updateOwner === "false") {
  st.update = { version: "0.4.13", owner: updateOwner === "true" }
}
if (!location.hash) location.hash = "#/settings/mydevices"
/* Mount only the Settings panes on their canonical `#/settings/*` routes. */
function Routed() {
  const [a, b, c, d, e] = useRoute()
  const seg = (s?: string) => s?.split("?")[0]
  if (a === "settings" && b === "mydevices") {
    if (seg(c) === "nodes" && d) return <MyDeviceNodeSettingsView key={seg(d)!} id={seg(d)!} tab={seg(e)} />
    return <MyDevicesSettingsPane focus={seg(c) === "clients" && d ? decodeURIComponent(seg(d)!) : undefined} />
  }
  if (a === "settings" && b === "devices") return <HubDevicesSettingsPane />
  if (a === "settings" && b === "health") {
    if (!st.owner) return <SettingsFallback kind="forbidden" name="运行状况" isDesktop />
    return <HealthSettingsPane />
  }
  return <SettingsFallback kind="unknown" name={[a, b, c].filter(Boolean).join("/")} isDesktop />
}
/* the Add device dialog, as the app opens it from a sheet */
function Sheet() {
  useStore()
  const sh = getSheet()
  return sh?.kind === "addDevice" ? <AddDeviceDialog key={JSON.stringify(sh.payload ?? {})} {...(sh.payload ?? {})} /> : null
}
const content = <SidebarProvider><Routed /><Sheet /></SidebarProvider>
void mountFixture(location.search.includes("strict") ? <StrictMode>{content}</StrictMode> : content)
