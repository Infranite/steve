/* Pure, platform-agnostic authorization and update-dot helpers for Settings panes.
 * Zero DOM/store runtime imports so `node --test` executes this module directly. */
import { WORKSPACE_SETTINGS_SCHEMA, type WorkspaceSettingKey } from "./gen/settings-schema.ts"

export type SettingScope = "member" | "workspace"

export type SchemaSettingSpec = {
  readonly key: WorkspaceSettingKey
  readonly values: readonly string[]
  readonly def: string
  readonly live: boolean
  readonly scope: SettingScope
}

/** Workspace-wide settings that require `workspace_members.role === "owner"` (`steve_core::models::WORKSPACE_OWNER_SETTINGS`). */
export const WORKSPACE_OWNER_SETTING_KEYS: ReadonlySet<WorkspaceSettingKey> = new Set<WorkspaceSettingKey>([
  "quiet",
  "noExecutor",
])

const ALL_SPECS = Object.values(WORKSPACE_SETTINGS_SCHEMA).flat() as readonly SchemaSettingSpec[]
const SPEC_BY_KEY = Object.fromEntries(ALL_SPECS.map((s) => [s.key, s])) as Record<
  WorkspaceSettingKey,
  SchemaSettingSpec
>

/** Schema spec for a setting key, directly from the Hub-generated settings schema. */
export function settingSpec(key: WorkspaceSettingKey): SchemaSettingSpec {
  return SPEC_BY_KEY[key]
}

/** Storage scope of a setting key from the Hub-generated settings schema (`member` | `workspace`). */
export function settingScope(key: WorkspaceSettingKey): SettingScope {
  return SPEC_BY_KEY[key].scope
}

/** Editability derived strictly from the Hub schema scope and workspace-owner contract (`st.workspace.role === "owner"`). */
export function settingEditAccess(
  key: WorkspaceSettingKey,
  role: { wsOwner: boolean },
): { scope: SettingScope; ownerOnly: boolean; editable: boolean } {
  const scope = settingScope(key)
  if (scope === "member") return { scope, ownerOnly: false, editable: true }
  const ownerOnly = WORKSPACE_OWNER_SETTING_KEYS.has(key)
  return { scope, ownerOnly, editable: !ownerOnly || role.wsOwner }
}

/** Update dot/notice visibility: Hub upgrades are gated strictly on `update.owner === true` (`StateUpdate.owner`). */
export function shouldShowUpdateIndicator(
  update: { version: string; owner?: boolean } | null | undefined,
): boolean {
  return Boolean(update?.owner)
}
