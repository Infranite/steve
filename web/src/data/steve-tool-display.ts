/* Pure TypeScript helpers for unwrapping and describing Steve gateway tool calls (`steve_tool_call`)
 * across transcripts, live activity, and right-rail action lists without pulling in React or i18n. */

const MCP_PREFIX_RE = /^(?:mcp__[^_]+__|mcp_steve_)/
const MAX_UNWRAP_DEPTH = 2
const MAX_DESC_CHARS = 160
const GENERIC_TARGET_KEYS = [
  "now",
  "summary",
  "question",
  "description",
  "query",
  "matter",
  "title",
  "text",
  "packet",
  "conv",
  "item_id",
  "path",
  "id",
  "space",
  "thread",
] as const

function isRecord(v: unknown): v is Record<string, unknown> {
  return typeof v === "object" && v !== null && !Array.isArray(v)
}

function parseRecord(v: unknown): Record<string, unknown> | undefined {
  if (isRecord(v)) return v
  if (typeof v === "string") {
    const trimmed = v.trim()
    if (trimmed.startsWith("{")) {
      try {
        const parsed: unknown = JSON.parse(trimmed)
        if (isRecord(parsed)) return parsed
      } catch {
        return undefined
      }
    }
  }
  return undefined
}

function clipText(raw: string, maxChars = MAX_DESC_CHARS): string {
  const firstLine = raw.split("\n")[0]?.trim() ?? ""
  if (firstLine.length <= maxChars) return firstLine
  return firstLine.slice(0, maxChars - 1) + "…"
}

/** Strip MCP transport prefixes (`mcp__steve__foo`, `mcp_steve_foo`, `mcp__srv__foo` -> `foo`). */
export function stripStevePrefix(name: string): string {
  return String(name ?? "").trim().replace(MCP_PREFIX_RE, "")
}

/** Unwrap indirect `steve_tool_call { name, arguments }` gateway invocations into canonical tool + args. */
export function unwrapSteveTool(
  rawName: string,
  rawArgs?: unknown,
): { tool: string; args: Record<string, unknown> | undefined } {
  let tool = stripStevePrefix(rawName)
  let args = parseRecord(rawArgs)
  for (let depth = 0; depth < MAX_UNWRAP_DEPTH; depth++) {
    if (tool !== "steve_tool_call" || !args) break
    const innerName = typeof args.name === "string" ? stripStevePrefix(args.name) : ""
    if (!innerName) break
    tool = innerName
    args = parseRecord(args.arguments)
  }
  return { tool, args }
}

/** Readable fallback label when a Steve tool has no i18n override (never returns bare "Steve"). */
export function formatSteveToolFallback(tool: string): string {
  const clean = stripStevePrefix(tool).replace(/^steve_/, "").replace(/_/g, " ").trim()
  if (!clean || clean.toLowerCase() === "steve") return stripStevePrefix(tool) || "tool"
  return clean
}

export function resolveSteveToolLabel(
  tool: string,
  lookup?: (name: string) => string | undefined,
): string {
  const short = stripStevePrefix(tool)
  const mapped = lookup?.(short)
  if (mapped && mapped !== "Steve" && mapped !== short) return mapped
  return formatSteveToolFallback(short)
}

/** Derive a concise human target/summary string from unwrapped Steve tool arguments. */
export function describeSteveTool(
  tool: string,
  args?: Record<string, unknown>,
  fallbackTarget?: string,
): string {
  const short = stripStevePrefix(tool)
  if (args) {
    if (short === "steve_digest_batch" && typeof args.limit === "number" && Number.isFinite(args.limit)) {
      return `limit ${args.limit}`
    }
    if (short === "steve_digest_read" && typeof args.packet === "string" && args.packet.trim()) {
      const chunk = typeof args.chunk === "number" ? ` #${args.chunk}` : ""
      return `${args.packet.trim()}${chunk}`
    }
    if (short === "steve_digest_chunk" || short === "steve_digest_finish") {
      for (const k of ["summary", "packet", "conv"] as const) {
        const v = args[k]
        if (typeof v === "string" && v.trim()) return clipText(v)
      }
    }
    for (const key of GENERIC_TARGET_KEYS) {
      const val = args[key]
      if (typeof val === "string" && val.trim()) {
        return clipText(val)
      }
    }
  }
  const fallback = String(fallbackTarget ?? "").trim()
  if (fallback && fallback !== "Steve") return clipText(fallback)
  return ""
}
