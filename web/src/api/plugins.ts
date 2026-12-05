/* Plugins & plugin theme manifests (GET /plugins, /plugins/themes, store, install & rollback actions). */
import { modReq } from "@/api"

/** a library's or a plugin's words: one string, or one per language */
export type PluginText = string | Record<string, string>
export type PluginConfigField = { key: string; label: PluginText; hint?: PluginText; secret: boolean; required: boolean }
export type PluginState = "starting" | "running" | "waiting" | "stopped"
export type PluginProcessStatus = { state: PluginState; pid?: number; error?: string }
export type PluginInstance = {
  instance: string
  connection: string | null
  status: PluginProcessStatus
  companion_status?: PluginProcessStatus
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
export type PluginUnsupportedReason = "kind" | "protocol_retired" | "protocol_newer" | "min_hub"
export type PluginVersionSummary = {
  version: string
  released_at?: number | null
  protocol: number
  min_hub?: string | null
  changelog?: PluginText | null
  compatible: boolean
  unsupported?: PluginUnsupportedReason | null
  available: boolean
  has_companion?: boolean
}
export type Plugin = {
  id: string; name: PluginText; summary: PluginText; kind: string; version: string; latest?: string
  platform?: string | null; platform_name?: PluginText | null; identities?: ("self" | "bot")[]
  capabilities?: PluginCapability[]; has_companion?: boolean; versions?: PluginVersionSummary[]
  homepage: string | null; config: PluginConfigField[]
  /** false: installed, and the library no longer lists it */
  listed: boolean
  /** this Hub cannot run any listed version: unknown kind, retired/newer protocol, or newer min_hub */
  unsupported: PluginUnsupportedReason | null
  /** the library has a build for the Hub's machine (or one for any machine) */
  available: boolean
  installed: {
    version: string
    previous_version?: string | null
    installed: number
    config: PluginConfigField[]
    has_companion?: boolean
    companion?: PluginCompanionInfo | null
  } | null
  update: boolean
  /** the caller's own */
  connections: PluginInstance[]
}
/** Structured cache/sync error code on a plugin library entry. */
export type PluginStoreErrorCode = "stale_index_cache"
/** Structured error code when `stores.json` library list itself fails strict parsing. */
export type PluginStoreListErrorCode = "invalid_store_list"
export type PluginStoresError = { code: PluginStoreListErrorCode; detail?: string }

/** Category of an unsupported non-v2 leftover directory left on disk. */
export type PluginLeftoverKind = "install" | "instance"
/** Low-cardinality reason a disk entry failed v2 deserialization (never carries file contents or host paths). */
export type PluginLeftoverReason =
  | "missing_manifest"
  | "unreadable"
  | "temporarily_unreadable"
  | "invalid_manifest"
  | "invalid_id"
export type PluginLeftover = {
  kind: PluginLeftoverKind
  key: string
  store?: string
  plugin?: string
  id?: string
  reason: PluginLeftoverReason
  /** `false` when manifest probing hit a transient I/O error or the entry is still active/referenced. */
  removable?: boolean
}
export type PluginLeftoverTarget =
  | { kind: "install"; store: string; plugin: string }
  | { kind: "instance"; id: string }

/** `address` and `error` are the owner's to see; low-cardinality `error_code` is exposed to all callers, and non-owners also get `failed` */
export type PluginStore = {
  id: string; name: PluginText | null; updated_at?: number | null; checked: number | null; official: boolean; private?: boolean
  plugins: Plugin[]; address?: string; error?: string | null; error_code?: PluginStoreErrorCode | null
  needs_refresh?: boolean; failed?: boolean
}
export type PluginsView = {
  target: string
  owner: boolean
  stores: PluginStore[]
  leftovers?: PluginLeftover[]
  stores_error?: PluginStoresError | null
}
export type PluginTheme = { store: string; plugin: string; version: string; manifest: unknown }

const e = encodeURIComponent
export const pluginsApi = {
  list: () => modReq<PluginsView>("GET", "/plugins"),
  themes: () => modReq<{ themes: PluginTheme[] }>("GET", "/plugins/themes"),
  addStore: (address: string, auth_token?: string) =>
    modReq<{ id: string; private: boolean }>("POST", "/plugins/stores", auth_token ? { address, auth_token } : { address }),
  /** `error`: the index could not be read this time; what was read before stays */
  refresh: (store: string) =>
    modReq<{ id: string; checked: number | null; error: string | null; error_code?: PluginStoreErrorCode | null; needs_refresh?: boolean }>(
      "POST",
      `/plugins/stores/${e(store)}/refresh`,
      {},
    ),
  resetStores: () => modReq<{ ok: true; reset: true }>("POST", "/plugins/stores/reset", {}),
  removeLeftover: (target: PluginLeftoverTarget) =>
    modReq<{ ok: true; revoked_vault_items: number }>("POST", "/plugins/leftovers/remove", target),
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
