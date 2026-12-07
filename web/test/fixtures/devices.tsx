import { mountFixture } from "./mount"
import { StrictMode } from "react"
import "../../src/index.css"
import { SidebarProvider } from "../../src/components/ui/sidebar"
import { DevicesRoute, HealthSettingsPane, HubDevicesSettingsPane, MyDeviceNodeSettingsView, MyDevicesSettingsPane } from "../../src/devices"
import { setPageWorkspace } from "../../src/api"
import { st } from "../../src/store"
import { getSheet, useRoute } from "../../src/ui"
import { useStore } from "../../src/store"
import { AddDeviceDialog } from "../../src/devices-add"

setPageWorkspace("fixture-workspace")
st.owner = !location.search.includes("member")
st.version = "0.2.112"
const updateOwner = new URLSearchParams(location.search).get("updateOwner")
if (updateOwner === "true" || updateOwner === "false") {
  st.update = { version: "0.4.13", owner: updateOwner === "true" }
}
if (!location.hash) location.hash = "#/settings/mydevices"
/* the devices panes under their Settings routes, as App.tsx mounts them (a route change remounts the page);
 * `#/devices…` mounts the tabbed Devices page, which the app no longer routes to */
function Routed() {
  const [a, b, c, d, e] = useRoute()
  const seg = (s?: string) => s?.split("?")[0]
  if (a === "settings" && b === "mydevices") {
    if (seg(c) === "nodes" && d) return <MyDeviceNodeSettingsView key={seg(d)} id={seg(d)!} tab={seg(e)} />
    return <MyDevicesSettingsPane focus={seg(c) === "clients" && d ? decodeURIComponent(seg(d)!) : undefined} />
  }
  if (a === "settings" && b === "devices") return <HubDevicesSettingsPane />
  if (a === "settings" && b === "health") return <HealthSettingsPane />
  return <DevicesRoute key={`${b}/${c}`} b={b} c={c} d={d} />
}
/* the Add device dialog, as the app opens it from a sheet */
function Sheet() {
  useStore()
  const sh = getSheet()
  return sh?.kind === "addDevice" ? <AddDeviceDialog key={JSON.stringify(sh.payload ?? {})} {...(sh.payload ?? {})} /> : null
}
const content = <SidebarProvider><Routed /><Sheet /></SidebarProvider>
void mountFixture(location.search.includes("strict") ? <StrictMode>{content}</StrictMode> : content)
