import type { ChanMessage } from "@/api/channels"
import type { UnsupportedCategory } from "@/gen/channel-v2"
/** Steve conversations in channel spaces and their message history. */
import { modReq, type ConversationMessage } from "@/api"

/** where a conversation lives: provider, space, group or DM */
export type ConvBadge = { space: string; space_id: string; name: string; kind: string; dm: boolean; system: string; provider: string; has_external: boolean; member_count: number; mode: "bot" | "self"
  /** true when this DM is your chat with yourself (newer Hubs) */
  self_chat?: boolean
  /** the other party of a DM, including contact avatar metadata (newer Hubs) */
  counterpart?: { account_id?: string; party_id: string | null; name: string; is_bot: boolean; avatar?: unknown } | null
  /** same-origin Hub-proxied space avatar URL (`/api/spaces/:id/avatar`) (newer Hubs) */
  avatar_url?: string | null
  /** opens the chat in its platform's own client; null when it has none (newer Hubs) */
  open_url?: string | null
  /** platform id owning `open_url` (newer Hubs) */
  open_provider?: string | null
  /** the channel account that speaks there; null once disconnected (newer Hubs) */
  connection?: string | null }
/** platform-agnostic authorship of a conversation's latest visible preview message */
export type LastAuthor = "me" | "steve" | "other"
/** structured metadata for system notices or single unsupported blocks, localized per viewer locale */
export type LastPreview =
  | { kind: "system_notice"; text?: string | null }
  | { kind: "unsupported"; category: UnsupportedCategory; platform_type: string; title?: string | null }
/** `unread`: new messages since you last opened it here, counted up to 100 (newer Hubs) */
export type ConvRow = ConvBadge & { count: number; last: number; last_text: string; last_preview?: LastPreview | null; last_author: LastAuthor; last_sender_name?: string | null; closed: boolean; unread?: number }
export type ConvMessage = ConversationMessage & { channel_message?: ChanMessage | null }

/** what Steve did with a received message of the record (#243) */
export type HandlingState = "answered" | "drafted" | "blocked" | "unknown" | "recalled" | "local" | "waiting" | "item" | "working" | "failed" | "skipped" | "decided" | "recorded" | "none"
export type SkipReasonCode =
  | "disclosure_nothing_left"
  | "research_ineligible"
  | "unverified_reply"
  | "write_blocked"
  | "composer_skip"
  | "ask_owner"
  | "not_as_you"
  | "handoff_ack_suppressed"
  | "discarded"
  | "owner_stopped"
export type SkipStageCode = "disclosure" | "eligibility" | "write_policy" | "outbound"
export type SkipActionCode = "draft_for_approval" | "inspect_space" | "view_connection"
export type SkipSpan = { text: string; reason: string }
export type SkipDetail = {
  code: SkipReasonCode
  stage: SkipStageCode | string
  summary?: string
  audience_summary?: string | null
  audience_external?: boolean | null
  audience_member_count?: number | null
  flagged_spans?: SkipSpan[]
  draft_text?: string | null
  actions?: SkipActionCode[]
  source_message_id?: string | null
}
/** `main_turn`: your `/bot` command answered in your own conversation (no account of yours may answer in the chat): its turn there */
export type Handling = { state: HandlingState; label: string; reason: string; error: string | null; item: string | null; decision: string | null; main_turn?: string | null; out_message_id?: string | null; out_status?: string | null; out_send_at?: number | null; skip?: SkipDetail | null }
/** one message of a channel conversation's record: received ones say what Steve did with them, sent ones their send state;
 *  `turn`: the conversation message that already shows it */
export type ConvRecord = ChanMessage & { turn: string | null; handling?: Handling; out?: { status: string; decision: string | null; error: string | null; send_at?: number | null } }
export type RecordBeforeCursor = { before: number; before_id: string }
export type RecordAfterCursor = { after: number; after_id: string }
export type RecordRemoteCursor = { before_ms: number; page_token?: string | null }
export type RecordRemoteStatus = "idle" | "fetched" | "exhausted" | "unsupported" | "unavailable" | "error"
export type RecordAroundFallback = "missing" | "purged"
export type RecordPage = {
  records: ConvRecord[]
  has_more: boolean
  next: RecordBeforeCursor | null
  has_newer?: boolean
  newer?: RecordAfterCursor | null
  around_found?: boolean
  around_reason?: RecordAroundFallback | null
  remote_more?: boolean
  remote_next?: RecordRemoteCursor | null
  history_end?: boolean
  remote_status?: RecordRemoteStatus
}
/** an entry of the channel switcher: a channel account you see and how many of its conversations have new messages */
export type ChannelEntry = { connection: string; name: string; provider: string; mode: "bot" | "self"; status: string; conversations: number; unread: number }

const e = encodeURIComponent

export type ConvPage = { conversations: ConvRow[]; total?: number; has_more?: boolean; next_offset?: number | null }
export type ConvState = "open" | "closed" | "all" | "replied"
export type StopConversationOutcome = "cancelling_active" | "stopped_queued" | "cleared_reaction" | "idle"
export type StopConversationRes = { ok: boolean; stopped: boolean; outcome: StopConversationOutcome; turns_cancelled?: number }
export const conversationsApi = {
  page: (q: string, state: ConvState, offset = 0, connection = "") => modReq<ConvPage>("GET", `/conversations?q=${e(q)}&state=${state}&offset=${offset}&limit=50${connection ? `&connection=${e(connection)}` : ""}`),
  /** the channel switcher */
  channels: () => modReq<{ channels: ChannelEntry[] }>("GET", "/conversations/channels").then((r) => r.channels),
  /** a page of the record, oldest first */
  record: (
    space: string,
    before?: RecordBeforeCursor | null,
    limit = 100,
    remote?: { includeRemote: true; before?: number; pageToken?: string | null },
  ) => {
    const q = new URLSearchParams({ limit: String(limit) })
    if (before) {
      q.set("before", String(before.before))
      q.set("before_id", before.before_id)
    }
    if (remote?.includeRemote) {
      q.set("include_remote", "true")
      if (remote.before != null) q.set("remote_before", String(remote.before))
      if (remote.pageToken?.trim()) q.set("remote_page_token", remote.pageToken.trim())
    }
    return modReq<RecordPage>("GET", `/conversations/${e(space)}/record?${q.toString()}`)
  },
  /** a context window of the record centered on a specific message, oldest first */
  recordAround: (space: string, messageId: string, limit?: number) => modReq<RecordPage>("GET", `/conversations/${e(space)}/record?around=${e(messageId)}${limit ? `&limit=${limit}` : ""}`),
  /** a newer page of the record strictly after the given cursor, oldest first */
  recordAfter: (space: string, after: RecordAfterCursor, limit = 100) => modReq<RecordPage>("GET", `/conversations/${e(space)}/record?limit=${limit}&after=${after.after}&after_id=${e(after.after_id)}`),
  read: (space: string, at: number) => modReq("POST", `/conversations/${e(space)}/read`, { at }),
  stop: (space: string, body?: { turn?: string; message_id?: string }) => modReq<StopConversationRes>("POST", `/conversations/${e(space)}/stop`, body ?? {}),
  preference: (space: string, closed: boolean) => modReq("PATCH", `/conversations/${e(space)}/preferences`, { closed }),
  messages: (space: string) => modReq<{ conversation: ConvBadge; messages: ConvMessage[] }>("GET", `/conversations/${e(space)}/messages`),
  /** promotes a disclosure-skipped reply into an owner-reviewed approval draft */
  draftSkipped: (messageId: string) => modReq<{ message_id: string | null; decision_id: string | null; status: string }>("POST", `/chan-messages/${e(messageId)}/draft-skipped`),
}
