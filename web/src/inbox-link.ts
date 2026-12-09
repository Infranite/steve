export const INBOX_FOCUS_PARAM = "focus"

/** Focus highlight ring applied when `#/inbox?focus=<id>` scrolls to a decision card or settled row. */
export const FOCUSED_CARD_RING_CLS = "ring-2 ring-blue/70 ring-offset-2 ring-offset-background"

/** How long a focused card keeps its highlight ring after scrolling into view. */
export const FOCUS_HIGHLIGHT_DURATION_MS = 2400

/** Canonical hash link opening the 「待我决定」 page scrolled to and highlighting `decisionId`. */
export function inboxDecisionHref(decisionId: string): string {
  const id = decisionId.trim()
  if (!id) return "#/inbox"
  return `#/inbox?${INBOX_FOCUS_PARAM}=${encodeURIComponent(id)}`
}

/** Extract a focused decision id from an `#/inbox?...` query string. */
export function parseInboxFocus(query?: string | null): string | null {
  if (!query) return null
  const raw = query.startsWith("?") ? query.slice(1) : query
  const value = new URLSearchParams(raw).get(INBOX_FOCUS_PARAM)?.trim()
  return value ? value : null
}
