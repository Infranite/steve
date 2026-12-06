/* Legacy hash-route redirects (Phase 1 A1, Appendix F).
 *
 * Pure and DOM-free so unit tests, App.tsx and NativeShellSession share the exact same mapping.
 * All legacy bookmarks, OAuth callbacks (`/#/accounts?error=…`, `/#/accounts/<id>`), GitHub App
 * callbacks (`/#/github?app=created`, `/#/github?error=…`), backend config-draft links
 * (`#/settings/data`), and Mac app menu links (`#/devices`, `#/devices/hub`) are caught here on
 * the web side without modifying the backend or Mac app. */

export type LegacyRedirectOptions = {
  /** Whether the signed-in user is a Hub administrator (`st.owner`). */
  hubAdmin: boolean
}

/** Splits a raw hash (`#/foo/bar?a=1`, `/foo/bar?a=1`, or `#/foo/bar/`) into normalized
 *  path segments (without empty trailing slash segment) plus the verbatim `?query` suffix. */
function splitHash(raw: string): { segments: string[]; query: string } | null {
  if (!raw) return null
  const normalized = raw.startsWith("#") ? raw.slice(1) : raw
  if (!normalized.startsWith("/")) return null
  const qIdx = normalized.indexOf("?")
  const pathPart = qIdx === -1 ? normalized : normalized.slice(0, qIdx)
  const query = qIdx === -1 ? "" : normalized.slice(qIdx)
  const trimmed = pathPart.replace(/^\/+/, "").replace(/\/+$/, "")
  if (!trimmed) return { segments: [], query }
  return { segments: trimmed.split("/"), query }
}

const joinTail = (base: string, tail: string[], query: string) =>
  (tail.length ? `${base}/${tail.join("/")}` : base) + query

/** Returns the canonical destination hash for a legacy route, or `null` when `hash` is already
 *  canonical (or not a managed legacy route). Preserves sub-paths and raw query parameters. */
export function resolveLegacyHash(hash: string, { hubAdmin }: LegacyRedirectOptions): string | null {
  const parsed = splitHash(hash)
  if (!parsed || parsed.segments.length === 0) return null
  const [root, sub, ...rest] = parsed.segments
  const tail = sub !== undefined ? [sub, ...rest] : []
  const { query } = parsed

  switch (root) {
    case "signals":
      return joinTail("#/auto/signals", tail, query)

    case "integrations":
      return joinTail("#/settings/connections", tail, query)

    case "accounts":
      return joinTail("#/settings/connections/accounts", tail, query)

    case "github":
      return joinTail("#/settings/connections/github", tail, query)

    case "capabilities":
      return joinTail("#/settings/caps", tail, query)

    case "vault":
      return joinTail("#/settings/vault", tail, query)

    case "devices": {
      if (!sub || sub === "overview") return "#/settings/mydevices" + query
      if (sub === "nodes") return joinTail("#/settings/mydevices/nodes", rest, query)
      if (sub === "clients") return joinTail("#/settings/mydevices/clients", rest, query)
      if (sub === "hub") return (hubAdmin ? joinTail("#/settings/devices", rest, "") : "#/settings/about") + query
      if (sub === "monitor") return (hubAdmin ? joinTail("#/settings/health", rest, "") : "#/settings/about") + query
      return "#/settings/mydevices" + query
    }

    case "settings": {
      if (sub === "data") return joinTail("#/settings/retention", rest, query)
      if (sub === "stats") return joinTail("#/settings/models", rest, query)
      if (sub === "runtime") return joinTail("#/settings/mydevices", rest, query)
      if (sub === "accounts") return joinTail("#/settings/connections/accounts", rest, query)
      return null
    }

    default:
      return null
  }
}
