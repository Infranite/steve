/* Pure, DOM-free Settings IA catalog and route resolution (Phase 1 A2, compare-settings.png).
 *
 * Single source of truth shared by:
 * - desktop SettingsSidebar (replaces the main sidebar while inside #/settings)
 * - mobile #/settings 3-group list (plus standalone About card)
 * - SettingsView route resolution (never returns a blank screen on unknown or admin-only categories)
 * - unit tests (web/test/settings-nav.test.mjs, executed directly by `node --test`).
 *
 * Counts: 21 categories for Hub admin (`st.owner === true`); 16 for non-admin
 * (hides the `hub` group [4] and `audit` [1]). */

export const SETTINGS_GROUPS = ["mine", "workspace", "hub", "end"] as const
export type SettingsGroupId = (typeof SETTINGS_GROUPS)[number]

/** Scrollable groups rendered in the sidebar body (and stacked sections on mobile);
 *  `end` (`about`) is pinned in the desktop footer and a standalone card at the bottom on mobile. */
export const SETTINGS_BODY_GROUPS = ["mine", "workspace", "hub"] as const
export type SettingsBodyGroupId = (typeof SETTINGS_BODY_GROUPS)[number]

export type SettingsCatId =
  | "profile"
  | "general"
  | "notify"
  | "look"
  | "myconn"
  | "mydevices"
  | "workspace"
  | "permissions"
  | "items"
  | "proposals"
  | "tags"
  | "models"
  | "connections"
  | "caps"
  | "vault"
  | "retention"
  | "audit"
  | "devices"
  | "health"
  | "plugins"
  | "storage"
  | "about"

export type SettingsCategorySpec = {
  readonly id: SettingsCatId
  readonly group: SettingsGroupId
  /** True for table / multi-section pages that use the wider 880px column (default 720px). */
  readonly wide?: boolean
  /** True when only Hub admins (`st.owner`) see and open this category. */
  readonly hubAdminOnly?: boolean
  /** True when this personal category is stored separately per workspace (shows scope note in header). */
  readonly wsScoped?: boolean
}

export const SETTINGS_DEFAULT_WIDTH_PX = 720
export const SETTINGS_WIDE_WIDTH_PX = 880
export const SETTINGS_DEFAULT_CAT: SettingsCatId = "general"

/** Canonical Settings categories in exact design order (compare-settings.png / proto-ia/data.ts). */
export const SETTINGS_CATEGORIES: readonly SettingsCategorySpec[] = Object.freeze([
  /* ── 我的 (6) ── */
  { id: "profile", group: "mine" },
  { id: "general", group: "mine" },
  { id: "notify", group: "mine", wsScoped: true },
  { id: "look", group: "mine" },
  { id: "myconn", group: "mine", wide: true, wsScoped: true },
  { id: "mydevices", group: "mine", wide: true },

  /* ── 工作空间 (10 for Hub admin; 9 for non-admin) ── */
  { id: "workspace", group: "workspace" },
  { id: "permissions", group: "workspace" },
  { id: "items", group: "workspace" },
  { id: "proposals", group: "workspace" },
  { id: "tags", group: "workspace" },
  { id: "models", group: "workspace", wide: true },
  { id: "connections", group: "workspace", wide: true },
  { id: "caps", group: "workspace" },
  { id: "vault", group: "workspace" },
  { id: "retention", group: "workspace" },
  { id: "audit", group: "workspace", hubAdminOnly: true },

  /* ── 这台 Hub (4, Hub admin only) ── */
  { id: "devices", group: "hub", hubAdminOnly: true },
  { id: "health", group: "hub", hubAdminOnly: true, wide: true },
  { id: "plugins", group: "hub", hubAdminOnly: true, wide: true },
  { id: "storage", group: "hub", hubAdminOnly: true },

  /* ── Footer (1, unlabelled) ── */
  { id: "about", group: "end" },
])

const BY_ID = new Map<string, SettingsCategorySpec>(SETTINGS_CATEGORIES.map((c) => [c.id, c]))

/** Look up a category spec by id (strips any `?query` suffix). */
export function findSettingsCategory(raw?: string | null): SettingsCategorySpec | undefined {
  if (!raw) return undefined
  const clean = raw.split("?")[0].replace(/^\/+|\/+$/g, "")
  return BY_ID.get(clean)
}

/** Categories visible to the signed-in caller (21 for Hub admin, 16 otherwise). */
export function visibleSettingsCategories({ hubAdmin }: { hubAdmin: boolean }): SettingsCategorySpec[] {
  return SETTINGS_CATEGORIES.filter((c) => hubAdmin || !c.hubAdminOnly)
}

export type VisibleSettingsGroup = {
  readonly id: SettingsGroupId
  readonly items: readonly SettingsCategorySpec[]
}

/** Non-empty settings groups in display order for the caller's role. */
export function visibleSettingsGroups({ hubAdmin }: { hubAdmin: boolean }): VisibleSettingsGroup[] {
  const visible = visibleSettingsCategories({ hubAdmin })
  return SETTINGS_GROUPS
    .map((id) => ({ id, items: visible.filter((c) => c.group === id) }))
    .filter((g) => g.items.length > 0)
}

export type SettingsRouteResolution =
  | { kind: "index" }
  | { kind: "ok"; spec: SettingsCategorySpec; widthPx: number }
  | { kind: "forbidden"; spec: SettingsCategorySpec }
  | { kind: "unknown"; raw: string }

/** Resolves `#/settings[/<rawCat>]` into an explicit UI state so unknown or admin-only
 *  categories never render a blank page. */
export function resolveSettingsCategory(
  rawCat: string | undefined | null,
  { hubAdmin, isDesktop }: { hubAdmin: boolean; isDesktop: boolean },
): SettingsRouteResolution {
  const clean = (rawCat ?? "").split("?")[0].replace(/^\/+|\/+$/g, "")
  if (!clean) {
    if (!isDesktop) return { kind: "index" }
    const def = BY_ID.get(SETTINGS_DEFAULT_CAT)!
    return { kind: "ok", spec: def, widthPx: def.wide ? SETTINGS_WIDE_WIDTH_PX : SETTINGS_DEFAULT_WIDTH_PX }
  }
  const spec = BY_ID.get(clean)
  if (!spec) return { kind: "unknown", raw: clean }
  if (spec.hubAdminOnly && !hubAdmin) return { kind: "forbidden", spec }
  return { kind: "ok", spec, widthPx: spec.wide ? SETTINGS_WIDE_WIDTH_PX : SETTINGS_DEFAULT_WIDTH_PX }
}

/** Canonical hash link for a settings category (and optional sub-path). */
export function settingsHref(id: SettingsCatId, sub?: string): string {
  const tail = sub ? `/${sub.replace(/^\/+/, "")}` : ""
  return `#/settings/${id}${tail}`
}

/** Content width (px) for a category or sub-route. */
export function settingsWidthPx(id: SettingsCatId): number {
  return BY_ID.get(id)?.wide ? SETTINGS_WIDE_WIDTH_PX : SETTINGS_DEFAULT_WIDTH_PX
}
