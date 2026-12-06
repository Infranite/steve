/* Single source of truth for navigation IA: sidebar groups, item ordering, mobile tabs, and route-to-item mapping
 * shared by the shell, mobile navigation, navigation usage telemetry and the Stats page. */

export const NAV_GROUPS = ["today", "work", "messages", "automate"] as const
export type NavGroup = (typeof NAV_GROUPS)[number]

/** Desktop sidebar scrollable groups (4 groups, 15 items; Settings sits standalone in the footer). */
export const SIDEBAR_SCROLL_GROUPS = NAV_GROUPS

export type SidebarNavKey =
  | "chat" | "inbox" | "items" | "calendar" | "todos"
  | "projects" | "knowledge"
  | "feed" | "channels" | "mail" | "contacts"
  | "bots" | "sessions" | "auto" | "stats"

/** Tracked destinations that live outside the 15-item sidebar (plus moved legacy keys for Stats history). */
export type ExtraNavKey =
  | "me" | "devices" | "accounts" | "vault" | "settings" | "publications" | "github"
  | "integrations" | "capabilities" | "signals"
export type NavItemKey = SidebarNavKey | ExtraNavKey

export type SidebarNavEntry = { h: string; l: SidebarNavKey; group: NavGroup }

/** Sidebar entries ordered per Phase 1 A1: unlabelled Today group matching the phone bottom tab bar,
 *  then Work, Messages & people, and Bots & automation (with Stats at the end). */
export const SIDEBAR_NAV: readonly SidebarNavEntry[] = [
  { h: "", l: "chat", group: "today" },
  { h: "inbox", l: "inbox", group: "today" },
  { h: "items", l: "items", group: "today" },
  { h: "calendar", l: "calendar", group: "today" },
  { h: "todos", l: "todos", group: "today" },
  { h: "projects", l: "projects", group: "work" },
  { h: "knowledge", l: "knowledge", group: "work" },
  { h: "feed", l: "feed", group: "messages" },
  { h: "channels", l: "channels", group: "messages" },
  { h: "mail", l: "mail", group: "messages" },
  { h: "contacts", l: "contacts", group: "messages" },
  { h: "bots", l: "bots", group: "automate" },
  { h: "sessions", l: "sessions", group: "automate" },
  { h: "auto", l: "auto", group: "automate" },
  { h: "stats", l: "stats", group: "automate" },
] as const

/** Phone bottom tab bar: identical order to the sidebar's unlabelled top group. */
export const MOBILE_TAB_KEYS: readonly SidebarNavKey[] = ["chat", "inbox", "items", "calendar", "todos"] as const

const EXTRA_HREF: Record<ExtraNavKey, string> = {
  me: "contacts/me",
  devices: "settings/mydevices",
  accounts: "settings/connections/accounts",
  vault: "settings/vault",
  settings: "settings",
  publications: "publications",
  github: "settings/connections/github",
  integrations: "settings/connections",
  capabilities: "settings/caps",
  signals: "auto/signals",
}

const SIDEBAR_BY_KEY = new Map<string, SidebarNavEntry>(SIDEBAR_NAV.map((e) => [e.l, e]))

/** Resolves any location hash (e.g. `#/items/ST-42`, `#/c/chan:1`, `#/im`, `#/contacts/me`) to its bounded nav key. */
export function navItemOf(hash: string): NavItemKey | null {
  const clean = hash.replace(/^#\/?/, "").split("?")[0]
  const [a = "", b = ""] = clean.split("/")
  if (!a || a === "c" || a === "im") return "chat"
  if (a === "contacts") return b === "me" ? "me" : "contacts"
  if (a === "orgs" || a === "teams") return "contacts"
  if (SIDEBAR_BY_KEY.has(a)) return a as SidebarNavKey
  if (Object.prototype.hasOwnProperty.call(EXTRA_HREF, a)) return a as ExtraNavKey
  return null
}

/** Whether a top-level route segment belongs to the main Chat highlight (main chat, channel thread, DM). */
export function isChatRoute(route: string): boolean {
  const clean = route.split("?")[0]
  return clean === "" || clean === "c" || clean === "im"
}

/** Route hash and group for any tracked nav item key (for Stats navigation usage display). */
export function navMetaOf(item: string): { href: string; group: NavGroup | "account" } | null {
  const entry = SIDEBAR_BY_KEY.get(item)
  if (entry) return { href: "#/" + entry.h, group: entry.group }
  if (Object.prototype.hasOwnProperty.call(EXTRA_HREF, item)) {
    return { href: "#/" + EXTRA_HREF[item as ExtraNavKey], group: item === "signals" ? "automate" : "account" }
  }
  return null
}
