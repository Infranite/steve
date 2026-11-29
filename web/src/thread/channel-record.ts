/* A channel conversation's record (#243, #706) as the IM page reads it: every message of the chat once, by time, on its
 * side, in runs under one name, and what Steve did with a message only where it changes something for you. Pure, so it
 * is tested without a page. */
import type { ConvRecord, HandlingState } from "@/api/conversations"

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

/** the detail after a handling's name: the failure's reason, else what the event was recorded with */
export function handlingDetail(h: { state: HandlingState; label: string; reason: string; error: string | null }): string {
  if (h.state === "failed" || h.state === "blocked" || h.state === "unknown") return h.error || h.reason || h.label
  if (h.state === "skipped" || h.state === "recorded" || h.state === "decided") return [h.label, h.reason].filter(Boolean).join(" · ")
  return ""
}

/** a channel conversation laid out as the chat itself (#706): a day's divider, a run of messages whose text is gone
 *  (folded into one line), or a message on its side, heading a run of the same sender's or not */
export type ImItem =
  | { k: "day"; at: number }
  | { k: "purged"; count: number; first: number; last: number }
  | { k: "msg"; r: ConvRecord; mine: boolean; head: boolean; asYou: boolean }

/** messages of one sender this close together read as one run under one name */
export const IM_RUN_GAP_MS = 5 * 60_000

/** whose a message is: yours (you wrote it, or Steve sent it as you) or someone's in the chat, a bot included */
export function imMine(r: Pick<ConvRecord, "direction" | "on_behalf" | "sender">, me: string | null | undefined): boolean {
  if (r.direction === "out") return r.on_behalf === "proxy"
  return !!me && r.sender.party_id === me
}

const gone = (r: ConvRecord) => !!r.purged || (r.text === null && !r.attachments?.length)
const senderKey = (r: ConvRecord, mine: boolean) => mine ? "me" : r.sender.party_id || (r.direction === "out" ? "out:" + (r.persona_id ?? r.sender.name) : "name:" + r.sender.name)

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
    const mine = imMine(r, me), key = senderKey(r, mine)
    const head = !prev || prev.key !== key || r.created - prev.at > IM_RUN_GAP_MS
    out.push({ k: "msg", r, mine, head, asYou: r.direction === "out" && r.on_behalf === "proxy" })
    prev = { key, at: r.created }
  }
  return out
}

/** what Steve did with a message, said under it only when it changes something for you: a draft, a block, an item, a
 *  card waiting for you, a failure, an answer given only in Steve, work under way. An answer is the next message; only
 *  recording it is the normal case and says nothing. A skip says nothing either, except on your own message: you called
 *  Steve and no answer is coming, so it says so and why */
const NOTABLE: ReadonlySet<HandlingState> = new Set(["drafted", "blocked", "unknown", "local", "waiting", "item", "working", "failed"])
export const handlingWorthSaying = (state: HandlingState | undefined, mine = false) => !!state && (NOTABLE.has(state) || (mine && state === "skipped"))
