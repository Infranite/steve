/* A channel conversation's record (#243, #706) as the IM page reads it: every message of the chat once, by time, on its
 * side, in runs under one name, and what Steve did with a message only where it changes something for you. Pure, so it
 * is tested without a page. */
import type { ConvRecord, ConvRow, Handling, HandlingState, RecordAfterCursor, RecordBeforeCursor, RecordPage, RecordRemoteCursor, RecordRemoteStatus, SkipDetail, SkipReasonCode } from "../api/conversations.ts"
import type { UnsupportedCategory } from "../gen/channel-v2/UnsupportedCategory.ts"
import { t as tr } from "../i18n/index.ts"

/** what the read marker needs of a conversation message */
type MsgLike = { id?: string; created?: number }

/** the newest time the record and the conversation show: how far you have read once it is on screen */
export function shownUpTo(msgs: readonly MsgLike[], records: readonly ConvRecord[]): number {
  let at = 0
  for (const m of msgs) if (m.created && m.created > at) at = m.created
  for (const r of records) if (r.created > at) at = r.created
  return at
}

/** how a handling reads: its tone, and whether it is worth a line at all (nothing known says nothing) */
export const HANDLING_TONE: Record<HandlingState, "success" | "warning" | "danger" | "info" | "neutral" | null> = {
  answered: "success", drafted: "warning", blocked: "danger", unknown: "warning", recalled: "neutral", local: "neutral", waiting: "warning", item: "info", working: "info", failed: "danger", skipped: "neutral", decided: "neutral", recorded: "neutral", none: null,
}

const INTERCEPTION_SKIP_CODES: ReadonlySet<SkipReasonCode> = new Set([
  "disclosure_nothing_left",
  "research_ineligible",
  "unverified_reply",
  "write_blocked",
])

/** True when a skip represents an active safety, eligibility, or write-policy interception. */
export function isInterceptionSkip(skip?: SkipDetail | null): boolean {
  return !!skip && INTERCEPTION_SKIP_CODES.has(skip.code)
}

/** True when the skip carries renderable basis metadata (audience, warning hints, summary, or spans). */
export function hasSkipBasis(skip?: SkipDetail | null): boolean {
  if (!skip) return false
  return Boolean(
    skip.audience_summary?.trim() ||
    skip.audience_member_count === 0 ||
    skip.audience_external === true ||
    skip.summary?.trim() ||
    skip.flagged_spans?.length,
  )
}

/** True when the skip carries expandable basis, spans, draft preview, or recovery actions. */
export function hasSkipDetails(skip?: SkipDetail | null): boolean {
  if (!skip) return false
  return Boolean(
    hasSkipBasis(skip) ||
    skip.draft_text?.trim() ||
    skip.actions?.length,
  )
}

/** Target route for the `view_connection` action in SkipDetailPanel. */
export function skipConnectionHref(connectionId?: string | null): string {
  const id = connectionId?.trim()
  return id ? "#/channels/acc/" + encodeURIComponent(id) : "#/channels"
}

/** Localized headline for a typed skip code. */
export function skipReasonLabel(code: SkipReasonCode): string {
  return tr(`thread:record.skipReason.${code}`)
}

/** Badge tone for a handling entry (upgrades intercepted skips from neutral to warning). */
export function handlingTone(state: HandlingState, skip?: SkipDetail | null): "success" | "warning" | "danger" | "info" | "neutral" | null {
  if (state === "skipped" && isInterceptionSkip(skip)) return "warning"
  return HANDLING_TONE[state] ?? "neutral"
}

function stripComposerPrefix(raw: string): string {
  let s = raw.trim()
  for (const lng of [undefined, "zh-CN"] as const) {
    const prefix = tr("thread:record.composerPrefix", lng ? { lng } : undefined).trim()
    if (prefix && s.startsWith(prefix)) {
      s = s.slice(prefix.length).trim()
      break
    }
  }
  return s
}

/** the detail after a handling's name: the failure's reason, else typed skip code or what the event was recorded with */
export function handlingDetail(h: { state: HandlingState; label: string; reason: string; error: string | null; skip?: SkipDetail | null }): string {
  const reason = stripComposerPrefix(h.reason)
  const label = h.label.trim()
  if (h.state === "failed" || h.state === "blocked" || h.state === "unknown") return h.error || reason || label
  if (h.state === "skipped" && h.skip) {
    const codeText = skipReasonLabel(h.skip.code)
    const summary = stripComposerPrefix(h.skip.summary || h.reason)
    if (h.skip.code === "composer_skip" && label) {
      if (!summary) return label
      if (label.includes(summary)) return label
      if (summary.includes(label)) return summary
      return `${label} · ${summary}`
    }
    if (!summary) return codeText
    if (summary.includes(codeText)) return summary
    if (codeText.includes(summary)) return codeText
    return `${codeText} · ${summary}`
  }
  if (h.state === "skipped" || h.state === "recorded" || h.state === "decided") {
    if (!label) return reason
    if (!reason) return label
    if (label.includes(reason)) return label
    if (reason.includes(label)) return reason
    return `${label} · ${reason}`
  }
  return ""
}

/** Tick interval for the outbound undo-window countdown display. */
export const UNDO_TICK_MS = 1_000

/** Remaining whole seconds in an approved message's undo window before `send_at`, or `0` once due/absent. */
export function pendingUndoSeconds(sendAt?: number | null, nowMs = Date.now()): number {
  if (sendAt == null || !Number.isFinite(sendAt) || sendAt <= nowMs) return 0
  return Math.ceil((sendAt - nowMs) / UNDO_TICK_MS)
}

/** Localized label for a `pending` outbound send: undo countdown while `send_at` is in the future, else `"正在发出"`. */
export function pendingStatusLabel(sendAt?: number | null, nowMs = Date.now()): string {
  const seconds = pendingUndoSeconds(sendAt, nowMs)
  return seconds > 0 ? tr("thread:chanOut.pendingUndo", { seconds }) : tr("thread:chanOut.pending")
}

/** Localized badge label for a `working` handling state driven strictly by structured `out_status` / `out_send_at`. */
export function workingHandlingLabel(h: Pick<Handling, "out_status" | "out_send_at">, nowMs = Date.now()): string {
  if (h.out_status === "checking") return tr("thread:chanOut.checking")
  if (h.out_status === "pending") return pendingStatusLabel(h.out_send_at, nowMs)
  return tr("thread:record.working")
}

/** outbound delivery line text: keeps detail without duplicating the status label when detail already states it */
export function outStatusText(label: string, error?: string | null): string {
  const detail = error?.trim()
  if (!detail) return label
  if (detail.toLowerCase().includes(label.toLowerCase())) return detail
  return `${label} · ${detail}`
}

export type AnswerTurnLike = {
  id?: string
  k: string
  origin?: string
  replyTo?: string
  steps?: unknown
  stopped?: unknown
}

/** a received message's id -> Steve's turn that answered it, matched by `origin` / `replyTo` rather than adjacent position */
export function answersOf<M extends AnswerTurnLike>(
  msgs: readonly M[],
  records: readonly { id: string; turn: string | null; direction: "in" | "out" }[],
): Map<string, M> {
  const out = new Map<string, M>()
  const byOrigin = new Map<string, M>()
  const at = new Map<string, number>()
  msgs.forEach((m, i) => {
    if (m.id) at.set(m.id, i)
    if (m.k !== "steve" || (!m.steps && !m.stopped)) return
    const ref = m.origin || m.replyTo
    if (ref) byOrigin.set(ref, m)
  })
  for (const r of records) {
    if (r.direction !== "in" || !r.turn) continue
    const matched = byOrigin.get(r.turn)
    if (matched) { out.set(r.id, matched); continue }
    const i = at.get(r.turn)
    if (i === undefined) continue
    for (let j = i + 1; j < msgs.length; j++) {
      const m = msgs[j]
      if (m.k === "me") break
      if (m.k === "steve" && !m.origin && !m.replyTo && (m.steps || m.stopped)) {
        out.set(r.id, m)
        break
      }
    }
  }
  return out
}

/** a channel conversation laid out as the chat itself (#706): a day's divider, a run of messages whose text is gone
 *  (folded into one line), a centered system notice line, or a message on its side, heading a run of the same sender's or not */
/** Who authored an IM timeline row, matching Hub `conversations.rs` (`LastAuthor`):
 *  outbound non-proxy replies (including live turns and `per_*` persona drafts) are Steve. */
export type ImAuthor = "me" | "steve" | "other"

export type ImItem =
  | { k: "day"; at: number }
  | { k: "purged"; count: number; first: number; last: number }
  | { k: "system"; r: ConvRecord }
  | { k: "msg"; r: ConvRecord; author: ImAuthor; mine: boolean; head: boolean; asYou: boolean }

/** messages of one sender this close together read as one run under one name */
export const IM_RUN_GAP_MS = 5 * 60_000

/** Classify a channel record's speaker consistently with the Hub conversation summary. */
export function imAuthor(
  r: Pick<ConvRecord, "direction" | "on_behalf" | "sender">,
  me: string | null | undefined,
): ImAuthor {
  if (r.direction === "out") return r.on_behalf === "proxy" ? "me" : "steve"
  return !!me && r.sender.party_id === me ? "me" : "other"
}

/** whose a message is: yours (you wrote it, or Steve sent it as you) or someone's in the chat, a bot included */
export function imMine(r: Pick<ConvRecord, "direction" | "on_behalf" | "sender">, me: string | null | undefined): boolean {
  return imAuthor(r, me) === "me"
}

const gone = (r: ConvRecord) => !!r.purged || (r.text === null && !r.attachments?.length && !r.content_v2?.blocks?.length)
const senderKey = (r: ConvRecord, author: ImAuthor) =>
  author === "me" ? "me" : author === "steve" ? "steve" : r.sender.party_id || ("name:" + r.sender.name)

/** True when a channel record renders as a centered system notice without a sender header:
 *  native `kind === "system_notice"` rows, plus legacy `kind === "message"` rows whose sole
 *  content is an untitled `UnsupportedCategory::System` block (no text matching). */
export function isSystemNoticeRecord(r: {
  kind?: string | null
  content_v2?: ConvRecord["content_v2"]
  attachments?: readonly unknown[] | null
}): boolean {
  if (r.kind === "system_notice") return true
  if (r.kind && r.kind !== "message") return false
  if (r.attachments?.length) return false
  const blocks = r.content_v2?.blocks
  if (!blocks || blocks.length !== 1) return false
  const only = blocks[0]
  return only.type === "unsupported" && only.unsupported.category === "system" && !only.unsupported.title?.trim()
}

/** the record (oldest first) as the IM reads: `me` is your party id */
export function imTimeline(records: readonly ConvRecord[], me: string | null | undefined): ImItem[] {
  const out: ImItem[] = []
  let day = "", prev: { key: string; at: number } | null = null
  for (const r of [...records].sort((a, b) => a.created - b.created || (a.id < b.id ? -1 : a.id > b.id ? 1 : 0))) {
    const d = new Date(r.created).toDateString()
    if (d !== day) { out.push({ k: "day", at: r.created }); day = d; prev = null }
    if (gone(r)) {
      const last = out.at(-1)
      if (last?.k === "purged") { last.count++; last.last = r.created } else out.push({ k: "purged", count: 1, first: r.created, last: r.created })
      prev = null
      continue
    }
    if (isSystemNoticeRecord(r)) {
      out.push({ k: "system", r })
      prev = null
      continue
    }
    const author = imAuthor(r, me)
    const mine = author === "me"
    const key = senderKey(r, author)
    const head = !prev || prev.key !== key || r.created - prev.at > IM_RUN_GAP_MS
    const sent = (r.out?.status ?? r.status) === "sent"
    out.push({ k: "msg", r, author, mine, head, asYou: r.direction === "out" && r.on_behalf === "proxy" && sent })
    prev = { key, at: r.created }
  }
  return out
}

/** what Steve did with a message, said under it only when it changes something for you: a draft, a block, an item, a
 *  card waiting for you, a failure, an answer given only in Steve, work under way. An answer is the next message; only
 *  recording it is the normal case and says nothing. A skip says nothing either, except on your own message: you called
 *  Steve and no answer is coming, so it says so and why */
const NOTABLE: ReadonlySet<HandlingState> = new Set(["drafted", "blocked", "unknown", "local", "waiting", "item", "working", "failed"])
export const handlingWorthSaying = (state: HandlingState | undefined, mine = false, skip?: SkipDetail | null) =>
  !!state && (NOTABLE.has(state) || (state === "skipped" && (mine || isInterceptionSkip(skip))))

/** whether an in-progress handling in this channel conversation can be stopped here:
 *  outbound replies already checking disclosure or handed to the outbox (`checking`/`pending`) and turns in the main conversation cannot */
export function canStopHandling(h?: Pick<Handling, "state" | "out_status" | "main_turn"> | null): boolean {
  return h?.state === "working" && h.out_status !== "pending" && h.out_status !== "checking" && !h.main_turn
}

/** Localized label for a structured unsupported block category (never uses English fallback prose). */
export function unsupportedCategoryLabel(category: UnsupportedCategory | string): string {
  switch (category) {
    case "system":
      return tr("channels:body.unsupportedCategory.system")
    case "card":
      return tr("channels:body.unsupportedCategory.card")
    case "app_object":
      return tr("channels:body.unsupportedCategory.app_object")
    case "media":
      return tr("channels:body.unsupportedCategory.media")
    case "financial":
      return tr("channels:body.unsupportedCategory.financial")
    default:
      return tr("channels:body.unsupportedCategory.other")
  }
}

/** Sidebar preview line for one conversation row: attributes the latest visible message to `me`,
 *  `steve` (or its speaking persona), or another sender's display name without repeating the
 *  counterpart's name in a 1:1 DM or prefixing an empty preview. */
export function conversationPreview(
  r: Pick<ConvRow, "dm" | "name" | "last_text" | "last_preview" | "last_author" | "last_sender_name">,
  steveName?: string,
): { sender: string | null; text: string } {
  let text = r.last_text.trim()
  if (r.last_preview?.kind === "system_notice") {
    return { sender: null, text: r.last_preview.text?.trim() || unsupportedCategoryLabel("system") }
  }
  if (r.last_preview?.kind === "unsupported") {
    text = r.last_preview.title?.trim() || unsupportedCategoryLabel(r.last_preview.category)
    if (r.last_preview.category === "system") {
      return { sender: null, text }
    }
  } else if (!text) {
    return { sender: null, text: tr("thread:conv.noPreview") }
  }
  if (r.last_author === "me") {
    return { sender: tr("thread:conv.lastAuthorMe"), text }
  }
  if (r.last_author === "steve") {
    return { sender: r.last_sender_name?.trim() || steveName?.trim() || "Steve", text }
  }
  const other = r.last_sender_name?.trim() || null
  if (r.dm && other && other === r.name.trim()) {
    return { sender: null, text }
  }
  return { sender: other, text }
}

/** Distance from the top edge (px) at which scrolling up auto-loads older conversation records. */
export const RECORD_SCROLL_TOP_LOAD_PX = 240
/** Maximum consecutive empty history pages (local or remote) before requiring manual retry. */
export const RECORD_REMOTE_AUTO_EMPTY_MAX = 2
/** Maximum number of record rows retained in memory across older/live updates. */
export const RECORD_MEMORY_MAX = 2000

export type OlderPagingState = {
  next: RecordBeforeCursor | null
  remoteMore: boolean
  remoteNext: RecordRemoteCursor | null
  historyEnd: boolean
  remoteStatus?: RecordRemoteStatus
}

/** Derives unified local + remote older-paging state from one Hub `RecordPage` payload. */
export function deriveOlderPagingState(
  page?: Pick<RecordPage, "has_more" | "next" | "remote_more" | "remote_next" | "history_end" | "remote_status"> | null,
): OlderPagingState {
  const next = page?.has_more ? page.next ?? null : null
  if (next) {
    return {
      next,
      remoteMore: false,
      remoteNext: null,
      historyEnd: false,
      remoteStatus: page?.remote_status,
    }
  }
  const remoteMore = page?.remote_more === true
  const remoteNext = remoteMore ? page?.remote_next ?? null : null
  const historyEnd = page?.history_end === true && !remoteMore
  return {
    next: null,
    remoteMore,
    remoteNext,
    historyEnd,
    remoteStatus: page?.remote_status,
  }
}

function compareRecords(a: Pick<ConvRecord, "created" | "id">, b: Pick<ConvRecord, "created" | "id">): number {
  return a.created - b.created || (a.id < b.id ? -1 : a.id > b.id ? 1 : 0)
}

/** Deduplicates and prepends older fetched records onto `existing` in ascending timeline order,
 *  trimming from the newest (tail) end when the buffer exceeds `maxKeep` so the oldest view stays intact. */
export function mergeOlderRecords(
  existing: readonly ConvRecord[],
  fetched: readonly ConvRecord[],
  maxKeep = RECORD_MEMORY_MAX,
): { records: ConvRecord[]; addedCount: number; trimmedNewer: RecordAfterCursor | null } {
  const cap = maxKeep > 0 ? maxKeep : RECORD_MEMORY_MAX
  const have = new Set(existing.map((r) => r.id))
  const added: ConvRecord[] = []
  for (const r of fetched) {
    if (have.has(r.id)) continue
    have.add(r.id)
    added.push(r)
  }
  const combined = added.length ? [...added, ...existing].sort(compareRecords) : [...existing]
  if (combined.length > cap) {
    const records = combined.slice(0, cap)
    const newest = records[records.length - 1]
    return {
      records,
      addedCount: added.length,
      trimmedNewer: newest ? { after: newest.created, after_id: newest.id } : null,
    }
  }
  return { records: combined, addedCount: added.length, trimmedNewer: null }
}

/** Deduplicates and appends newer fetched records onto `existing` in ascending timeline order,
 *  trimming from the oldest (head) end when the buffer exceeds `maxKeep`. */
export function mergeNewerRecords(
  existing: readonly ConvRecord[],
  fetched: readonly ConvRecord[],
  maxKeep = RECORD_MEMORY_MAX,
): { records: ConvRecord[]; trimmedOlder: RecordBeforeCursor | null } {
  const cap = maxKeep > 0 ? maxKeep : RECORD_MEMORY_MAX
  const byId = new Map(existing.map((r) => [r.id, r]))
  for (const r of fetched) {
    byId.set(r.id, r)
  }
  const combined = Array.from(byId.values()).sort(compareRecords)
  if (combined.length > cap) {
    const records = combined.slice(combined.length - cap)
    const oldest = records[0]
    return {
      records,
      trimmedOlder: oldest ? { before: oldest.created, before_id: oldest.id } : null,
    }
  }
  return { records: combined, trimmedOlder: null }
}

/** Merges a fresh latest-page live reload with previously loaded older records without dropping
 *  scrolled history or resetting older-paging cursors back to the newest slice, while never
 *  stitching a silent middle gap when `freshPage` has no overlap with `prev.records`. */
export function mergeLiveRecordReload(
  prev: (OlderPagingState & { records: readonly ConvRecord[] }) | undefined,
  freshPage: Pick<RecordPage, "records" | "has_more" | "next" | "remote_more" | "remote_next" | "history_end" | "remote_status">,
  maxKeep = RECORD_MEMORY_MAX,
  keepOldest = false,
): OlderPagingState & { records: ConvRecord[]; newer: RecordAfterCursor | null } {
  const freshPaging = deriveOlderPagingState(freshPage)
  const cap = maxKeep > 0 ? maxKeep : RECORD_MEMORY_MAX
  if (!prev || !prev.records.length) {
    return { records: [...freshPage.records], ...freshPaging, newer: null }
  }
  if (!freshPage.records.length) {
    return {
      records: [...prev.records],
      next: prev.next,
      remoteMore: prev.remoteMore,
      remoteNext: prev.remoteNext,
      historyEnd: prev.historyEnd,
      remoteStatus: prev.remoteStatus,
      newer: null,
    }
  }
  const freshHead = freshPage.records[0]
  const prevTail = prev.records[prev.records.length - 1]
  const freshById = new Map(freshPage.records.map((r) => [r.id, r]))
  const hasOverlap =
    !freshPage.has_more ||
    prev.records.some((r) => freshById.has(r.id)) ||
    compareRecords(prevTail, freshHead) >= 0
  if (!hasOverlap) {
    if (keepOldest) {
      return {
        records: [...prev.records],
        next: prev.next,
        remoteMore: prev.remoteMore,
        remoteNext: prev.remoteNext,
        historyEnd: prev.historyEnd,
        remoteStatus: prev.remoteStatus,
        newer: { after: prevTail.created, after_id: prevTail.id },
      }
    }
    return { records: [...freshPage.records], ...freshPaging, newer: null }
  }
  const keptOlder: ConvRecord[] = []
  for (const r of prev.records) {
    if (freshById.has(r.id)) continue
    if (compareRecords(r, freshHead) < 0) keptOlder.push(r)
  }
  const merged = [...keptOlder, ...freshPage.records].sort(compareRecords)
  if (merged.length > cap) {
    if (keepOldest) {
      const records = merged.slice(0, cap)
      const newest = records[records.length - 1]
      return {
        records,
        next: prev.next,
        remoteMore: prev.remoteMore,
        remoteNext: prev.remoteNext,
        historyEnd: prev.historyEnd,
        remoteStatus: prev.remoteStatus,
        newer: newest ? { after: newest.created, after_id: newest.id } : null,
      }
    }
    const records = merged.slice(merged.length - cap)
    const oldest = records[0]
    return {
      records,
      next: { before: oldest.created, before_id: oldest.id },
      remoteMore: false,
      remoteNext: null,
      historyEnd: false,
      remoteStatus: "idle",
      newer: null,
    }
  }
  if (keptOlder.length > 0) {
    return {
      records: merged,
      next: prev.next,
      remoteMore: prev.remoteMore,
      remoteNext: prev.remoteNext,
      historyEnd: prev.historyEnd,
      remoteStatus: prev.remoteStatus,
      newer: null,
    }
  }
  if (prev.historyEnd && !prev.next && prev.records[0]?.id === freshHead.id && !freshPaging.next && !freshPaging.remoteMore) {
    return {
      records: merged,
      next: null,
      remoteMore: false,
      remoteNext: null,
      historyEnd: true,
      remoteStatus: prev.remoteStatus ?? freshPaging.remoteStatus,
      newer: null,
    }
  }
  return { records: merged, ...freshPaging, newer: null }
}

/** True when the scroller should keep pinning to the bottom across layout/content updates.
 * Returns false once the user has moved upward away from the bottom (even before the async
 * `scroll` event fires), while still returning true if content shrank and clamped `scrollTop`. */
export function shouldStayPinnedBottom(args: {
  stuck: boolean
  scrollTop: number
  lastTop: number
  scrollHeight: number
  clientHeight: number
  stickPx: number
}): boolean {
  if (!args.stuck) return false
  const dist = args.scrollHeight - args.scrollTop - args.clientHeight
  return !(args.scrollTop < args.lastTop - 1 && dist >= args.stickPx)
}

/** True when an intentional upward scroll near the top edge should trigger automatic older-record loading. */
export function shouldAutoLoadOlder(params: {
  scrollTop: number
  scrollHeight: number
  clientHeight: number
  stuckAtBottom: boolean
  scrolledUp: boolean
  thresholdPx?: number
  hasNext: boolean
  hasRemote: boolean
  loadingOlder: boolean
  olderError: string
  emptyAutoAttempts: number
  maxEmptyAutoAttempts?: number
}): boolean {
  if (!params.scrolledUp) return false
  if (params.loadingOlder || params.olderError) return false
  if (!params.hasNext && !params.hasRemote) return false
  if (params.scrollHeight <= params.clientHeight + 2) return false
  if (params.stuckAtBottom) return false
  if (params.emptyAutoAttempts >= (params.maxEmptyAutoAttempts ?? RECORD_REMOTE_AUTO_EMPTY_MAX)) {
    return false
  }
  return params.scrollTop <= (params.thresholdPx ?? RECORD_SCROLL_TOP_LOAD_PX)
}
