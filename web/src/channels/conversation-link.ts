/* Canonical routing and display constants for jumping from a channel decision card
 * into Steve's IM conversation view (`#/c/chan:<space>?m=<message>`). Pure module so
 * Node unit tests can import it directly without browser/Vite dependencies. */

/** Collapsed height threshold (px) for long original messages inside decision cards (~5–6 lines). */
export const ORIGINAL_MESSAGE_COLLAPSED_MAX_HEIGHT_PX = 132

/** Canonical hash route to open a channel conversation in Steve, optionally anchored to a message. */
export function conversationMessageHref(spaceId: string, messageId?: string | null): string {
  const trimmedSpace = spaceId.trim()
  const conv = trimmedSpace.startsWith("chan:") ? trimmedSpace : `chan:${trimmedSpace}`
  const base = `#/c/${encodeURIComponent(conv)}`
  const msg = messageId?.trim()
  return msg ? `${base}?m=${encodeURIComponent(msg)}` : base
}

/** Parses the second hash route segment of `#/c/<space>[?m=<messageId>]` into `{ space, messageId }`. */
export function parseImRouteSegment(segment: string): { space: string; messageId?: string } {
  const q = segment.indexOf("?")
  const rawSpace = q >= 0 ? segment.slice(0, q) : segment
  const rawQuery = q >= 0 ? segment.slice(q + 1) : ""
  let space: string
  try {
    space = decodeURIComponent(rawSpace)
  } catch {
    space = rawSpace
  }
  const messageId = rawQuery ? new URLSearchParams(rawQuery).get("m")?.trim() || undefined : undefined
  return { space, messageId }
}

/** Picks the message to locate in the conversation: the original incoming message (`reply_to.id`)
 *  when present, otherwise the decision's own subject message id. */
export function targetConversationMessage(
  ctx: { reply_to?: { id: string } | null } | null | undefined,
  subjectId?: string | null,
): string | undefined {
  const id = ctx?.reply_to?.id?.trim() || subjectId?.trim()
  return id || undefined
}
