/* Pure formatting and folding helpers for structured owner decision cards. */
import type { CardOption } from "./gen/CardOption.ts"
import type { CardSourceKind } from "./gen/CardSourceKind.ts"
import { CARD_BODY_FOLD_CHARS, CARD_BODY_FOLD_LINES } from "./gen/card-constants.ts"

export function displayChars(text: string): number {
  let units = 0
  for (const ch of text.trim()) {
    units += (ch.codePointAt(0) ?? 0) <= 0x7f ? 1 : 2
  }
  return Math.ceil(units / 2)
}

export function needsCardBodyFold(body: string): boolean {
  const trimmed = body.trim()
  if (!trimmed) return false
  if (displayChars(trimmed) > CARD_BODY_FOLD_CHARS) return true
  return trimmed.split(/\r?\n/).length > CARD_BODY_FOLD_LINES
}

function hasUnclosedCodeFence(text: string): boolean {
  let open = false
  for (const line of text.split(/\r?\n/)) {
    if (line.trimStart().startsWith("```")) open = !open
  }
  return open
}

export function previewFoldedBody(body: string): string {
  const trimmed = body.trim()
  const lines = trimmed.split(/\r?\n/).slice(0, CARD_BODY_FOLD_LINES)
  const byLines = lines.join("\n")
  if (displayChars(byLines) <= CARD_BODY_FOLD_CHARS) {
    return hasUnclosedCodeFence(byLines) ? `${byLines}\n\`\`\`\n…` : `${byLines}\n…`
  }
  const budget = CARD_BODY_FOLD_CHARS * 2
  let used = 0
  let out = ""
  for (const ch of byLines) {
    const w = (ch.codePointAt(0) ?? 0) <= 0x7f ? 1 : 2
    if (used + w > budget) break
    used += w
    out += ch
  }
  const clipped = out.trimEnd()
  return hasUnclosedCodeFence(clipped) ? `${clipped}\n\`\`\`\n…` : `${clipped}…`
}

/** Validates a decision card source URL against the safe protocol whitelist (`http://`, `https://`,
 *  or in-app `#/`) and rejects whitespace or control characters to prevent `href` XSS. */
export function classifyCardHref(
  raw?: string | null,
): { kind: "external" | "internal"; href: string } | null {
  if (typeof raw !== "string") return null
  for (const ch of raw) {
    const cp = ch.codePointAt(0) ?? 0
    if (cp < 0x20 || cp === 0x7f || (cp >= 0x80 && cp <= 0x9f)) return null
  }
  const href = raw.trim()
  if (!href) return null
  for (const ch of href) {
    if (/\s/.test(ch)) return null
  }
  if (/^https?:\/\/.+$/i.test(href)) return { kind: "external", href }
  if (/^#\//.test(href)) return { kind: "internal", href }
  return null
}

export function sourceBadgePrefix(kind: CardSourceKind): string {
  switch (kind) {
    case "item":
      return "Item"
    case "session":
      return "Session"
    case "chat":
      return "Chat"
    case "pull_request":
      return "PR"
    case "mail":
      return "Mail"
    case "flow":
      return "Flow"
    case "project":
      return "Project"
    case "account":
      return "Account"
  }
}

export function optionEffectRows(options?: CardOption[], optionIds?: string[] | boolean): CardOption[] {
  if (!options?.length || optionIds === false) return []
  const allowed = Array.isArray(optionIds) ? new Set(optionIds) : null
  return options.filter((opt) => opt.effect.trim().length > 0 && (!allowed || allowed.has(opt.id)))
}
