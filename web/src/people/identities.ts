/** Pure person-identity grouping and formatting rules shared by people, contacts and holdings views.
 *  Zero DOM/i18n imports so Node unit tests can import it directly. */

export type IdentityHandleKind = "union" | "open" | "tenant" | "service" | "app" | "other"
export type IdentitySourceKind = "hosted" | "bot_sync" | "connected" | "recorded"
export type IdentityStatusCode =
  | "self_ok" | "self_reauth" | "self_error" | "self_paused" | "self_revoked"
  | "bot_ok" | "bot_reauth" | "bot_error" | "bot_paused" | "bot_revoked"
  | "connected_ok" | "connected_reauth" | "connected_error" | "connected_paused" | "connected_revoked"
  | "disconnected"
  | "recorded"

export type IdentityHandleInput = {
  handle: string
  opaque?: boolean
  connection_id?: string | null
}

export type IdentityConnectionInput = {
  id: string
  status: string
  caps?: string[]
  last_sync?: number | null
  adapter?: string
  identity?: string
  plugin_id?: string | null
  tenant_name?: string | null
}

export type IdentityAccountInput = {
  id: string
  system: { id: string; name: string; kind?: string }
  kind?: string
  handle: string
  handle_opaque?: boolean
  handles?: IdentityHandleInput[]
  display_name?: string
  label?: string
  verified?: boolean
  source?: string
  source_label?: string
  connection?: IdentityConnectionInput | null
}

export type IdentityHandleEntry = {
  handle: string
  opaque: boolean
  kind: IdentityHandleKind
  accountId: string
  connectionId: string | null
  sourceKind: IdentitySourceKind
  sourceLabel: string
  pluginId: string | null
}

export type PersonIdentity = {
  /** Stable React key (`system:<id>` for merged opaque platform rows, `account:<id>` for readable rows). */
  key: string
  system: { id: string; name: string; kind: string }
  /** `true` when this platform uses opaque machine IDs that stay folded into the detail drawer. */
  opaque: boolean
  /** Primary human-readable text (never an opaque raw ID; empty when neither account nor person has a readable name). */
  primary: string
  /** Optional tenant/organization suffix provided by the upstream connection (never a raw realm like `lark-1`). */
  tenant: string | null
  /** Combined primary display line (`primary · tenant` when tenant is present and distinct). */
  primaryText: string
  /** Typed status code rendered via i18n in the UI layer. */
  statusCode: IdentityStatusCode
  /** `true` when at least one underlying account has a live/configured connection. */
  connected: boolean
  /** Primary account ID (connected account prioritized first). */
  primaryAccountId: string
  /** All underlying accounts merged into this row (connected accounts first). */
  accounts: IdentityAccountInput[]
  /** Deduplicated raw handles across all merged accounts, for the detail drawer. */
  handles: IdentityHandleEntry[]
  /** Distinct non-empty source labels across merged accounts. */
  sourceLabels: string[]
}

const PREFIX_HANDLE_RE = /^(ou|on|cli|oc|u|uid)_[A-Za-z0-9]{6,}$/
const QUALIFIED_EXT_WS_RE = /^[a-z0-9._-]{1,64}:(id|stable):[^\s]+$/

const READABLE_SYSTEMS = new Set(["mail", "gmail", "outlook", "icloud", "gcal", "phone", "github", "bank"])
const OPAQUE_SYSTEMS = new Set(["ext_ws", "feishu", "feishu_app", "feishu_tenant", "slack"])

const STATUS_SEVERITY: Record<string, number> = {
  error: 4,
  reauth: 3,
  paused: 2,
  revoked: 1,
  ok: 0,
}

/** Mirrors Rust `enrich::is_qualified_platform_id` (`union:…`, `tenant:…:uid:…`, `app:…:open:…`). */
function isQualifiedPlatformId(n: string): boolean {
  if (/\s/.test(n)) return false
  if (n.startsWith("union:")) return n.length > "union:".length
  if (n.startsWith("tenant:")) {
    const rest = n.slice("tenant:".length)
    const idx = rest.indexOf(":uid:")
    return idx > 0 && idx + ":uid:".length < rest.length
  }
  if (n.startsWith("app:")) {
    const rest = n.slice("app:".length)
    const idx = rest.indexOf(":open:")
    return idx > 0 && idx + ":open:".length < rest.length
  }
  return false
}

/** Returns `true` when `value` is empty or matches an opaque machine/platform identifier.
 *  Canonical single source on the web, aligned with Rust `enrich::looks_like_handle`. */
export function looksLikeOpaqueHandle(value: string): boolean {
  const s = value.trim()
  return !s || PREFIX_HANDLE_RE.test(s) || QUALIFIED_EXT_WS_RE.test(s) || isQualifiedPlatformId(s)
}

/** Returns `true` when `value` is empty, matches an opaque machine/platform identifier, equals
 *  any handle in `handles` (case-insensitively), or equals the `:value` tail after the last `:`
 *  of a qualified handle such as `realm:id:value`. Mirrors Rust `enrich::matches_raw_handle`. */
export function matchesRawHandle(value: string, handles: readonly string[] = []): boolean {
  if (looksLikeOpaqueHandle(value)) return true
  const lower = value.trim().toLowerCase()
  for (const raw of handles) {
    const h = raw.trim().toLowerCase()
    if (!h) continue
    if (h === lower) return true
    const colon = h.lastIndexOf(":")
    if (colon >= 0 && colon + 1 < h.length && h.slice(colon + 1) === lower) return true
  }
  return false
}

function rawHandlesOf(account: IdentityAccountInput): string[] {
  const out: string[] = []
  const primary = account.handle.trim()
  if (primary) out.push(primary)
  if (account.handles) {
    for (const item of account.handles) {
      const h = item.handle.trim()
      if (h) out.push(h)
    }
  }
  return out
}

/** Determines whether an account's primary handle is opaque and must stay out of the main row. */
export function isOpaqueAccount(account: IdentityAccountInput): boolean {
  if (typeof account.handle_opaque === "boolean") return account.handle_opaque
  const handle = account.handle.trim()
  if (!handle) return true
  if (READABLE_SYSTEMS.has(account.system.id)) return false
  if (OPAQUE_SYSTEMS.has(account.system.id)) return !handle.includes("@")
  return looksLikeOpaqueHandle(handle)
}

/** Classifies a raw handle string for display grouping inside the detail drawer. */
export function classifyHandleKind(handle: string): IdentityHandleKind {
  const s = handle.trim()
  if (s.startsWith("union:") || /^on_[A-Za-z0-9]{6,}$/.test(s)) return "union"
  if ((s.startsWith("app:") && s.includes(":open:")) || /^ou_[A-Za-z0-9]{6,}$/.test(s)) return "open"
  if (s.startsWith("tenant:")) return "tenant"
  if (QUALIFIED_EXT_WS_RE.test(s)) return "service"
  if (/^cli_[A-Za-z0-9]{6,}$/.test(s)) return "app"
  return "other"
}

/** Classifies how a handle/account was learned for detail-drawer provenance badges. */
export function accountSourceKind(account: IdentityAccountInput, connectionId?: string | null): IdentitySourceKind {
  const conn = account.connection
  if (conn) {
    if (conn.identity === "self" || conn.adapter === "ext_ws" || conn.adapter === "feishu_user") return "hosted"
    if (conn.identity === "bot" || conn.adapter === "ext_ws.bot" || conn.adapter === "feishu_app") return "bot_sync"
    return "connected"
  }
  if (connectionId || account.source === "sync") return "bot_sync"
  return "recorded"
}

/** Picks the cleanest human-readable display string for a single account (never an opaque raw ID
 *  or qualified `:value` tail). */
export function readableAccountText(
  account: IdentityAccountInput,
  personName?: string,
  extraHandles: readonly string[] = [],
): string {
  const rawHandles = extraHandles.length > 0
    ? [...rawHandlesOf(account), ...extraHandles]
    : rawHandlesOf(account)
  const opaque = isOpaqueAccount(account)
  if (!opaque) {
    const handle = account.handle.trim()
    const dn = account.display_name?.trim() ?? ""
    if (
      (account.system.id === "bank" || account.kind === "bank_card") &&
      dn &&
      !matchesRawHandle(dn, rawHandles)
    ) {
      return `${dn} · ${handle}`
    }
    if (handle) return handle
  }
  const candidates = [
    account.label?.trim() ?? "",
    account.display_name?.trim() ?? "",
    personName?.trim() ?? "",
  ]
  for (const c of candidates) {
    if (c && !matchesRawHandle(c, rawHandles)) return c
  }
  return ""
}

/** Picks the row title and optional monospace handle subtitle for `#/settings/connections/accounts`:
 *  - Opaque accounts hide their machine handle and show only a readable name (never a raw ID).
 *  - Non-opaque accounts preserve a user-edited `display_name` (such as `"AWS 主账号"` or
 *    `"招商银行信用卡"`) as the title and show `handle` once in the subtitle when distinct. */
export function accountRowDisplay(
  account: IdentityAccountInput,
  personName?: string,
): { title: string; subtitleHandle: string | null } {
  const opaque = isOpaqueAccount(account)
  if (opaque) {
    return {
      title: readableAccountText(account, personName),
      subtitleHandle: null,
    }
  }
  const rawHandles = rawHandlesOf(account)
  const handle = account.handle.trim()
  const dn = account.display_name?.trim() ?? ""
  const label = account.label?.trim() ?? ""
  const title = (dn && !matchesRawHandle(dn, rawHandles))
    ? dn
    : (label && !matchesRawHandle(label, rawHandles))
      ? label
      : (handle || readableAccountText(account, personName))
  const subtitleHandle = handle && handle !== title && !title.includes(handle) ? handle : null
  return { title, subtitleHandle }
}

/** Picks the left-hand display label for a merge proposal card without leaking opaque handles or
 *  `:value` tails from `from.name`. Empty `text` means the caller should render a localized unnamed
 *  placeholder. */
export function proposalFromDisplay(m: {
  from: { name: string }
  from_label?: string
  from_nameless?: boolean
  account?: { handle: string; opaque?: boolean; system_name?: string } | null
}): { text: string; mono: boolean; nameless: boolean } {
  const handle = m.account?.handle?.trim() ?? ""
  const handles = handle ? [handle] : []
  const accountOpaque = m.account
    ? (typeof m.account.opaque === "boolean" ? m.account.opaque : looksLikeOpaqueHandle(handle))
    : true
  const nameless = typeof m.from_nameless === "boolean"
    ? m.from_nameless
    : matchesRawHandle(m.from.name, handles)
  if (m.account && !accountOpaque && handle) {
    return { text: handle, mono: true, nameless }
  }
  const label = m.from_label?.trim() ?? ""
  if (label && !matchesRawHandle(label, handles)) {
    return { text: label, mono: false, nameless }
  }
  if (!nameless) {
    const name = m.from.name.trim()
    if (name && !matchesRawHandle(name, handles)) {
      return { text: name, mono: false, nameless: false }
    }
  }
  return { text: "", mono: false, nameless: true }
}

function normalizeConnStatus(status: string): "ok" | "reauth" | "error" | "paused" | "revoked" {
  switch (status) {
    case "ok":
    case "reauth":
    case "error":
    case "paused":
    case "revoked":
      return status
    default:
      return "error"
  }
}

function summarizeStatus(accounts: IdentityAccountInput[]): { statusCode: IdentityStatusCode; connected: boolean } {
  const connected = accounts.filter((a): a is IdentityAccountInput & { connection: IdentityConnectionInput } => Boolean(a.connection))
  if (connected.length > 0) {
    let worst = normalizeConnStatus(connected[0].connection.status)
    for (const a of connected.slice(1)) {
      const next = normalizeConnStatus(a.connection.status)
      if ((STATUS_SEVERITY[next] ?? 0) > (STATUS_SEVERITY[worst] ?? 0)) worst = next
    }
    const prefix = connected.some((a) => a.connection.identity === "self" || a.connection.adapter === "ext_ws" || a.connection.adapter === "feishu_user")
      ? "self"
      : connected.some((a) => a.connection.identity === "bot" || a.connection.adapter === "ext_ws.bot" || a.connection.adapter === "feishu_app")
        ? "bot"
        : "connected"
    return { statusCode: `${prefix}_${worst}` as IdentityStatusCode, connected: true }
  }
  if (accounts.some((a) => a.source === "connect")) {
    return { statusCode: "disconnected", connected: false }
  }
  return { statusCode: "recorded", connected: false }
}

function collectHandles(accounts: IdentityAccountInput[]): IdentityHandleEntry[] {
  const byHandle = new Map<string, IdentityHandleEntry>()
  for (const account of accounts) {
    const rawList: IdentityHandleInput[] = account.handles && account.handles.length > 0
      ? account.handles
      : account.handle.trim()
        ? [{ handle: account.handle, opaque: isOpaqueAccount(account), connection_id: null }]
        : []
    const pluginId = account.connection?.plugin_id?.trim() || null
    const sourceLabel = account.source_label?.trim() || ""
    for (const item of rawList) {
      const handle = item.handle.trim()
      if (!handle) continue
      const entry: IdentityHandleEntry = {
        handle,
        opaque: typeof item.opaque === "boolean" ? item.opaque : isOpaqueAccount(account),
        kind: classifyHandleKind(handle),
        accountId: account.id,
        connectionId: item.connection_id ?? null,
        sourceKind: accountSourceKind(account, item.connection_id),
        sourceLabel,
        pluginId,
      }
      const existing = byHandle.get(handle)
      if (!existing || (entry.pluginId && !existing.pluginId) || (entry.connectionId && !existing.connectionId)) {
        byHandle.set(handle, entry)
      }
    }
  }
  return [...byHandle.values()]
}

function orderAccounts(accounts: IdentityAccountInput[]): IdentityAccountInput[] {
  return [...accounts].sort((a, b) => {
    const aConn = a.connection ? 0 : 1
    const bConn = b.connection ? 0 : 1
    if (aConn !== bConn) return aConn - bConn
    const aOk = a.connection?.status === "ok" ? 0 : 1
    const bOk = b.connection?.status === "ok" ? 0 : 1
    if (aOk !== bOk) return aOk - bOk
    return 0
  })
}

/** Groups a person's accounts into display rows:
 *  - Multiple opaque accounts on the same platform (`system.id`) merge into ONE unified row.
 *  - Human-readable accounts (email, phone, GitHub username, masked card) stay distinct per handle,
 *    while deduplicating identical handles on the same platform. */
export function groupPersonIdentities(accounts: IdentityAccountInput[], personName?: string): PersonIdentity[] {
  const buckets = new Map<string, { opaque: boolean; items: IdentityAccountInput[] }>()
  const opaqueHandles: string[] = []
  for (const account of accounts) {
    const opaque = isOpaqueAccount(account)
    if (opaque) opaqueHandles.push(...rawHandlesOf(account))
    const bucketKey = opaque
      ? `opaque:${account.system.id}`
      : `readable:${account.system.id}:${account.handle.trim().toLowerCase()}`
    const existing = buckets.get(bucketKey)
    if (existing) {
      existing.items.push(account)
    } else {
      buckets.set(bucketKey, { opaque, items: [account] })
    }
  }

  const out: PersonIdentity[] = []
  for (const { opaque, items } of buckets.values()) {
    const sorted = orderAccounts(items)
    const head = sorted[0]
    const system = {
      id: head.system.id,
      name: head.system.name,
      kind: head.system.kind ?? "other",
    }
    let primary = ""
    for (const a of sorted) {
      const text = readableAccountText(a, personName, opaque ? opaqueHandles : [])
      if (text) {
        primary = text
        break
      }
    }
    const tenant = sorted
      .map((a) => a.connection?.tenant_name?.trim() ?? "")
      .find((t) => t.length > 0 && !matchesRawHandle(t, opaque ? opaqueHandles : [])) ?? null
    const primaryText = tenant && primary && !primary.includes(tenant)
      ? `${primary} · ${tenant}`
      : primary
    const { statusCode, connected } = summarizeStatus(sorted)
    const handles = collectHandles(sorted)
    const sourceLabels = [...new Set(sorted.map((a) => a.source_label?.trim() ?? "").filter(Boolean))]
    out.push({
      key: opaque ? `system:${system.id}` : `account:${head.id}`,
      system,
      opaque,
      primary,
      tenant,
      primaryText,
      statusCode,
      connected,
      primaryAccountId: head.id,
      accounts: sorted,
      handles,
      sourceLabels,
    })
  }
  return out
}
