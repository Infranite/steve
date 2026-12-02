/* Plugins & plugin theme manifests (GET /plugins, /plugins/themes, store, install & rollback actions). */
import { modReq } from "@/api"

/** a library's or a plugin's words: one string, or one per language */
export type PluginText = string | Record<string, string>
export type PluginConfigField = { key: string; label: PluginText; hint?: PluginText; secret: boolean; required: boolean }
export type PluginState = "starting" | "running" | "waiting" | "stopped"
export type PluginProcessStatus = { state: PluginState; pid?: number; error?: string }
export type PluginDomainId = "im" | "calendar" | "docs" | "directory" | "mail" | "repo" | "tasks"
export type PluginLinkedSummary = {
  domain: PluginDomainId
  count: number
  active?: number
  errors?: number
  href: string
}
export type PluginInstance = {
  instance: string
  connection: string | null
  account_name?: string | null
  status: PluginProcessStatus
  companion_status?: PluginProcessStatus
  linked?: PluginLinkedSummary[]
}
export type PluginCompanionScope = "shared" | "per_instance"
export type PluginCompanionInfo = {
  id: string
  scope: PluginCompanionScope
  configured: boolean
  config: PluginConfigField[]
  status?: PluginProcessStatus
  endpoint?: string
}
export type PluginCapabilityRisk = "read" | "write" | "act_as_user"
export type PluginCapability = { id: string; risk: PluginCapabilityRisk; label?: PluginText }
export type PluginVersionSummary = {
  version: string
  released_at?: number | null
  protocol: number
  min_hub?: string | null
  changelog?: PluginText | null
  compatible: boolean
  available: boolean
  has_companion?: boolean
}
export type Plugin = {
  id: string; name: PluginText; summary: PluginText; kind: string; version: string; latest?: string
  platform?: string | null; platform_name?: PluginText | null; identities?: ("self" | "bot")[]
  capabilities?: PluginCapability[]; domains?: PluginDomainId[]; linked_totals?: PluginLinkedSummary[]
  has_companion?: boolean; versions?: PluginVersionSummary[]
  homepage: string | null; config: PluginConfigField[]
  /** false: installed, and the library no longer lists it */
  listed: boolean
  /** this Hub cannot run any listed version: unknown kind, incompatible protocol, or newer min_hub */
  unsupported: "kind" | "protocol" | "min_hub" | null
  /** the library has a build for the Hub's machine (or one for any machine) */
  available: boolean
  installed: {
    version: string
    previous_version?: string | null
    installed: number
    config: PluginConfigField[]
    has_companion?: boolean
    companion?: PluginCompanionInfo | null
    private_data_bytes?: number
  } | null
  update: boolean
  /** the caller's own */
  connections: PluginInstance[]
}
/** `address` and `error` are the owner's to see; anyone else gets `failed` */
export type PluginStore = {
  id: string; name: PluginText | null; updated_at?: number | null; checked: number | null; official: boolean; private?: boolean
  plugins: Plugin[]; address?: string; error?: string | null; failed?: boolean
}
export type PluginsView = { target: string; owner: boolean; stores: PluginStore[] }
export type PluginTheme = { store: string; plugin: string; version: string; manifest: unknown }

const e = encodeURIComponent
export const pluginsApi = {
  list: () => modReq<PluginsView>("GET", "/plugins"),
  themes: () => modReq<{ themes: PluginTheme[] }>("GET", "/plugins/themes"),
  addStore: (address: string, auth_token?: string) =>
    modReq<{ id: string; private: boolean }>("POST", "/plugins/stores", auth_token ? { address, auth_token } : { address }),
  /** `error`: the index could not be read this time; what was read before stays */
  refresh: (store: string) => modReq<{ id: string; checked: number | null; error: string | null }>("POST", `/plugins/stores/${e(store)}/refresh`, {}),
  removeStore: (store: string) => modReq<{ ok: true }>("DELETE", `/plugins/stores/${e(store)}`),
  /** also the update: installs the latest compatible version (or a specific historical version) */
  install: (store: string, plugin: string, version?: string) =>
    modReq<{ version: string; previous_version?: string | null; installed: number }>(
      "POST",
      `/plugins/installed/${e(store)}/${e(plugin)}`,
      version ? { version } : {},
    ),
  rollback: (store: string, plugin: string, version?: string) =>
    modReq<{ version: string; previous_version?: string | null; installed: number }>(
      "POST",
      `/plugins/installed/${e(store)}/${e(plugin)}/rollback`,
      version ? { version } : {},
    ),
  configureCompanion: (store: string, plugin: string, config: Record<string, string>) =>
    modReq<PluginCompanionInfo>(
      "PUT",
      `/plugins/installed/${e(store)}/${e(plugin)}/companion`,
      { config },
    ),
  uninstall: (store: string, plugin: string, purgeData = false) =>
    modReq<{ ok: true }>(
      "DELETE",
      `/plugins/installed/${e(store)}/${e(plugin)}${purgeData ? "?purge_data=true" : ""}`,
    ),
  /** the settings go straight into the body, never anywhere else */
  connect: (
    store: string,
    plugin: string,
    config: Record<string, string>,
    identity?: "self" | "bot",
    companionConfig?: Record<string, string>,
  ) => {
    const body: Record<string, unknown> = { config }
    if (identity) body.identity = identity
    if (companionConfig) body.companion_config = companionConfig
    return modReq<{ instance: string; connection: string }>(
      "POST",
      `/plugins/installed/${e(store)}/${e(plugin)}/connect`,
      body,
    )
  },
}
