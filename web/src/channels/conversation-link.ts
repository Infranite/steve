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

export type OwnedDraftSets = {
  decisions: ReadonlySet<string>
  subjects: ReadonlySet<string>
}

export type DraftRecordLike = {
  id: string
  direction: string
  out?: { status: string; decision: string | null } | null
}

/** True when a channel record is rendered once by `<ConversationDraft>` rather than the IM timeline. */
export function isOwnedDraftRecord(record: DraftRecordLike, owned: OwnedDraftSets): boolean {
  return (
    record.direction === "out" &&
    record.out?.status === "draft" &&
    ((!!record.out.decision && owned.decisions.has(record.out.decision)) || owned.subjects.has(record.id))
  )
}

/** True when an anchored focus id belongs to an open `<ConversationDraft>` bubble, matching either
 *  its `subject_id` directly or a filtered draft record owned only via `out.decision`. */
export function isOwnedDraftAnchor(
  focusId: string,
  records: readonly DraftRecordLike[],
  owned: OwnedDraftSets,
): boolean {
  return owned.subjects.has(focusId) || records.some((r) => r.id === focusId && isOwnedDraftRecord(r, owned))
}

/** Resolves the header fallback banner for the active anchor only, ignoring stale server or client
 *  fallback state from a previous `?m=` anchor during same-conversation transitions. */
export function activeFocusFallback<T extends string>(
  focus: string | undefined,
  anchoredTo: string | undefined,
  serverFallback: T | null | undefined,
  unresolved: { focus: string; reason: T } | null,
): T | null {
  if (!focus) return null
  if (anchoredTo === focus && serverFallback) return serverFallback
  return unresolved?.focus === focus ? unresolved.reason : null
}
