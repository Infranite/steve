/* Pure, platform-agnostic authorization and update-dot helpers for Settings panes.
 * Zero DOM/store runtime imports so `node --test` executes this module directly. */
import { WORKSPACE_SETTINGS_SCHEMA, type WorkspaceSettingKey } from "./gen/settings-schema.ts"

export type SettingScope = "member" | "workspace"
export type SettingEditor = "member" | "workspace_owner"

export type SchemaSettingSpec<K extends string = WorkspaceSettingKey> = {
  readonly key: K
  readonly values: readonly string[]
  readonly def: string
  readonly live: boolean
  readonly scope: SettingScope
  readonly editor: SettingEditor
  readonly offValue?: string
}

/** Derives all setting metadata and editability lookups from a single schema index. */
export function createSettingsAccess<K extends string>(
  schema: Readonly<Record<string, readonly SchemaSettingSpec<K>[]>>,
) {
  const allSpecs = Object.values(schema).flat()
  const byKey = new Map<string, SchemaSettingSpec<K>>(allSpecs.map((s) => [s.key, s]))
  const memberScopedKeys: ReadonlySet<string> = new Set(
    allSpecs.filter((s) => s.scope === "member").map((s) => s.key),
  )

  const settingSpec = (key: K): SchemaSettingSpec<K> => {
    const spec = byKey.get(key)
    if (!spec) throw new Error(`Unknown setting key in schema: ${String(key)}`)
    return spec
  }

  const settingScope = (key: K): SettingScope => settingSpec(key).scope

  const requiresWorkspaceOwner = (key: string): boolean =>
    byKey.get(key)?.editor === "workspace_owner"

  const settingEditAccess = (
    key: K,
    role: { wsOwner: boolean },
  ): { scope: SettingScope; ownerOnly: boolean; editable: boolean } => {
    const spec = settingSpec(key)
    if (spec.scope === "member") return { scope: spec.scope, ownerOnly: false, editable: true }
    const ownerOnly = spec.editor === "workspace_owner"
    return { scope: spec.scope, ownerOnly, editable: !ownerOnly || role.wsOwner }
  }

  return {
    allSpecs,
    memberScopedKeys,
    settingSpec,
    settingScope,
    requiresWorkspaceOwner,
    settingEditAccess,
  }
}

const defaultAccess = createSettingsAccess<WorkspaceSettingKey>(WORKSPACE_SETTINGS_SCHEMA)

/** Member-scoped setting keys derived strictly from the Hub-generated settings schema. */
export const MEMBER_SCOPED_SETTINGS: ReadonlySet<string> = defaultAccess.memberScopedKeys

/** Schema spec for a setting key, directly from the Hub-generated settings schema. */
export const settingSpec: (key: WorkspaceSettingKey) => SchemaSettingSpec = defaultAccess.settingSpec

/** Storage scope of a setting key from the Hub-generated settings schema (`member` | `workspace`). */
export const settingScope: (key: WorkspaceSettingKey) => SettingScope = defaultAccess.settingScope

/** Whether changing `key` requires a workspace owner (`editor === "workspace_owner"` in Hub schema). */
export const settingRequiresWorkspaceOwner: (key: string) => boolean =
  defaultAccess.requiresWorkspaceOwner

/** Editability derived strictly from the Hub schema (`scope` + `editor`) and workspace-owner role. */
export const settingEditAccess: (
  key: WorkspaceSettingKey,
  role: { wsOwner: boolean },
) => { scope: SettingScope; ownerOnly: boolean; editable: boolean } = defaultAccess.settingEditAccess

/** Update dot/notice visibility: Hub upgrades are gated strictly on `update.owner === true` (`StateUpdate.owner`). */
export function shouldShowUpdateIndicator(
  update: { version: string; owner?: boolean } | null | undefined,
): update is { version: string; owner: true } {
  return update?.owner === true
}
