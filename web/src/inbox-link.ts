export const INBOX_FOCUS_PARAM = "focus"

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
