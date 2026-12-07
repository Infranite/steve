/* Device settings panes mounted inside Settings: My devices (#/settings/mydevices), Node detail
 * (#/settings/mydevices/nodes/<id>[/<tab>]), Hub devices (#/settings/devices), and Health (#/settings/health). */
import { DevicesProvider } from "@/devices-data"
import { HubTab } from "@/devices-hub"
import { NodesTab } from "@/devices-nodes"
import { ClientsTab } from "@/devices-clients"
import { MonitorTab } from "@/devices-monitor"
import { NodePage } from "@/devices-node"
import { parseNodeTab } from "@/node-detail-model"
import { PasskeysSection } from "@/vault/settings"
import "./devices.css"

/** 设置 · 我的 · 我的设备: Nodes, signed-in clients, local verification (passkeys), and access tokens. */
export function MyDevicesSettingsPane({ focus }: { focus?: string }) {
  return (
    <DevicesProvider>
      <div className="device-page flex min-w-0 flex-col gap-8" data-my-devices-pane>
        <NodesTab />
        <ClientsTab focus={focus} middleSlot={<PasskeysSection />} />
      </div>
    </DevicesProvider>
  )
}

/** 设置 · 我的 · 我的设备 › Node 详情, embedded in the Settings frame. */
export function MyDeviceNodeSettingsView({ id, tab }: { id: string; tab?: string }) {
  return (
    <DevicesProvider>
      <NodePage key={id} id={decodeURIComponent(id)} tab={parseNodeTab(tab)} />
    </DevicesProvider>
  )
}

/** 设置 · 这台 Hub · 设备 (Hub admin only): Hub metadata, all-members Node admin table, defaults, and sign-in methods. */
export function HubDevicesSettingsPane() {
  return (
    <DevicesProvider>
      <div className="device-page">
        <HubTab />
      </div>
    </DevicesProvider>
  )
}

/** 设置 · 这台 Hub · 运行状况 (Hub admin only): unified health overview, alerts, trends, matrices & auto-reclaim. */
export function HealthSettingsPane() {
  return (
    <DevicesProvider>
      <div className="device-page">
        <MonitorTab />
      </div>
    </DevicesProvider>
  )
}
