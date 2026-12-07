import type { BotNotices, ItemIntakeMode, ParticipationMode } from "@/gen"
export type { BotNotices, ItemIntakeMode, ParticipationMode }
import type { ChannelAttachment } from "@/api/channel-content"
import type { EmojiRef } from "@/gen/channel-v2/EmojiRef"
import type { MessageContent } from "@/gen/channel-v2/MessageContent"
/** Channel accounts, spaces, personas and message controls. */
import { modReq, qs, type Proposal } from "@/api"
import { accountsApi, type RAccount, type RConnection, type RDevice, type RDeviceStatus } from "@/api/accounts"
import { integrationsApi, providerByAdapter, type Integrations } from "@/api/integrations"
import { lazy } from "@/api/accounts"
import { fetchSharedPersonas, invalidatePersonas } from "@/data/personas"
import { t } from "@/i18n"

const e = encodeURIComponent
const get = <T>(p: string) => modReq<T>("GET", p)
const post = <T = any>(p: string, b: unknown = {}) => modReq<T>("POST", p, b)
const patch = <T = any>(p: string, b: unknown) => modReq<T>("PATCH", p, b)
const del = <T = any>(p: string) => modReq<T>("DELETE", p)

/* ───────── shapes (§5.1) ───────── */
export type PersonaRef = { id: string; name: string; inherited?: boolean }
export type When =
  | { kind: "mention_or_dm" | "mention" | "dm" | "reply_to_me" | "external" | "all" | "other_group" }
  | { kind: "keyword"; words: string[] }
  | { kind: "intent"; text: string }
  | { kind: "member"; parties: string[]; teams: string[] }
  | { kind: "hours"; outside: boolean; start: string; end: string; days: number[] }
export type Act = "reply" | "draft" | "record" | "create_item" | "handoff"
export type Rule = { when: When; act: Act }
export type Level = "public" | "conclusion" | "reasoning" | "never"
/** your attention to a space (domain-model.md §1.4): 实时 · 不提醒 · 屏蔽 */
export type Attention = "realtime" | "quiet" | "blocked"
/** Steve's role there, from the voice identity's rules */
export type Role = "answer" | "draft" | "record" | "observe"
export type SpaceIdentity = { connection_id: string; mode: "bot" | "self"; name: string; account_id: string }
/** a setting that is on but does not apply here (or what applies instead), next to that setting */
export type Conflict = { key: "rules" | "flow" | "trigger" | "voice" | string; level: "conflict" | "info"; text: string }
export type Space = {
  /** `connection_id` is the voice: the identity Steve acts through here */
  id: string; connection_id: string; kind: "group" | "topic_group" | "dm" | "self_dm" | "channel" | "thread" | "mail_thread" | "meeting" | string; name: string; member_count: number; has_external: boolean; status: "active" | "left" | "archived" | string
  persona: PersonaRef | null; duty: string; rules: Rule[] | null; effective_rules: Rule[]; flow_id: string | null; participation_mode: ParticipationMode; item_intake: ItemIntakeMode; item_intake_set_by: string | null; collab: boolean; memory_scope: "space" | "persona"; disclosure: Level
  item_defaults: { tags: string[]; project_id: string | null; bot_id: string | null }; configured: boolean; teams: string[]; revision: number; last_message: number | null
  attention: Attention; bot_notices: BotNotices; role: Role; voice: (SpaceIdentity & { chosen: boolean }) | null; identities: SpaceIdentity[]
  title: string; counterpart: { account_id: string; party_id: string | null; name: string; is_bot: boolean; avatar?: unknown } | null; self_chat: boolean
  suggest_quiet: string | null; conflicts: Conflict[]
  /** opens the chat in its platform's own client; null when it has none */
  open_url: string | null
  /** platform id owning `open_url` (e.g. `feishu`, `slack`) */
  open_provider?: string | null
  /** same-origin Hub-proxied space avatar URL (`/api/spaces/:id/avatar`) */
  avatar_url?: string | null
  /** per-space `[AI]` prefix override on your own account (`null` = follow account) */
  ai_mark?: boolean | null
  /** resolved `[AI]` prefix setting for outgoing replies in this space */
  effective_ai_mark?: boolean
}
export type BasisEntry = { source_type: string; source_id: string; source_label: string; level: Level; effective: Level; used: string; out: "verbatim" | "conclusion" | "reasoning" | "blocked" }
/** `unchecked`: the check model gave no answer (not a leak); `checking`: it still runs after the draft was written */
export type Basis = { verdict: "pass" | "rewritten" | "drafted" | "unchecked" | "checking"; entries: BasisEntry[]; rewrites: { from: string; to: string; reason: string }[] }
export type ChanReaction = {
  actor: { name: string; party_id: string | null; account_id?: string | null }
  emoji: string
  emoji_ref?: EmojiRef | null
  origin: string
  at: number
}
export type ChanMessage = {
  attachments?: ChannelAttachment[]
  id: string; space_id: string; direction: "in" | "out"; sender: { name: string; party_id: string | null; account_id?: string | null; avatar?: unknown }; persona_id: string | null; on_behalf: "none" | "persona" | "proxy"
  text: string | null; status: "received" | "draft" | "pending" | "sent" | "failed" | "unknown" | "recalled"; work_item_id: string | null; decision_id: string | null; created: number; sent: number | null; purged: number | null; basis: Basis | null
  /** only recorded as history when it came in: written before the connection was on, or arrived too late (newer Hubs) */
  history?: "before" | "late" | "backfill" | null
  /** opens it, or its chat where the platform has no link to one message, in the platform's own client (newer Hubs) */
  open_url?: string | null
  /** platform id owning `open_url` (newer Hubs) */
  open_provider?: string | null
  /** active incoming reactions on this message (#277) */
  reactions?: ChanReaction[]
  /** structured channel.v2 three-layer content AST, when stored */
  content_v2?: MessageContent | null
  /** message row kind ("message" or "system_notice") */
  kind?: "message" | "system_notice" | string | null
  /** unix ms of the latest edit, when edited */
  edited_at?: number | null
  /** unix ms of recall/deletion, when deleted */
  deleted_at?: number | null
}
export type SpaceDetail = Space & { recent: ChanMessage[] }
export type Reveal = { name: boolean; role: boolean; ai: boolean; steve: boolean; owner: boolean }
export type Persona = {
  id: string; name: string; avatar: { seed?: string }; bot_id: string; intro: string; soul: string; reveal: Reveal; signature: string; is_default: boolean; intro_preview: string
  used_by: { accounts: { account_id: string; name: string }[]; spaces: { id: string; name: string; own: boolean }[] }; revision: number
}
export type PersonaInput = { name?: string; bot_id?: string; intro?: string; soul?: string; reveal?: Partial<Reveal>; signature?: string }
export type SpacePatch = Partial<{ persona_id: string | null; duty: string; rules: Rule[] | null; participation_mode: ParticipationMode; item_intake: ItemIntakeMode; attention: Attention; bot_notices: BotNotices; ai_mark: boolean | null; voice: string | null; collab: boolean; memory_scope: "space" | "persona"; disclosure: Level; item_defaults: Space["item_defaults"] }>
/** `who`: "me", "*" (anyone where the words work) or contact ids; `reply`: where the answer goes */
export type Trigger = { on: boolean; words: string[]; where: string[]; who: string[]; reply: "thread" | "quote" | "message"; mark: boolean; ignore_prefixes?: string[] }
/** a permission row the Hub checked when it verified the bot (feishu.md §2.5) */
export type PermissionCheck = { scope: string; purpose: string; level: "required" | "suggested" | "directory" | "optional"; status: "granted" | "missing" | "unknown" | "not_requested" }

/** 接入账号: a connection that receives messages, with what the channel module knows about it */
export type ChannelAccount = {
  connection: RConnection; account: RAccount; mode: "bot" | "self"; name: string
  /** where it comes from (飞书 / Lark, Slack…); from the integrations list, else the adapter id */
  provider: { id: string; name: string }
  /** the bot's default persona (`null` for your own account, which speaks as you) */
  persona: PersonaRef | null; personaBot: string | null
  rules: Rule[]; trigger: Trigger | null
  spaces: Space[]; permissions: PermissionCheck[] | null
  /** How messages arrive, as declared by the channel side. */
  receive: string | null
  /** the wait after you approve a message before it goes out, in seconds: as set (`null`: the default) and the default */
  sendDelay: { set: number | null; def: number }
  /** whether outgoing replies sent as you carry the `[AI]` prefix by default (true when absent) */
  aiMark: boolean
}

export type FeishuRegistrationVerifyKind =
  | "verify_token_rejected"
  | "verify_token_network"
  | "verify_bot_unavailable"
  | "verify_not_self_built"
  | "verify_brand_mismatch"
  | "verify_network"
  | "verify_timeout"
  | "verify_rate_limited"
  | "verify_upsert_rejected"
  | "verify_missing_credentials"
  | "verify_vault_unavailable"
  | "verify_failed"

export type FeishuRegistration = {
  id: string; brand: "feishu" | "lark"
  state: "pending" | "credentials_saved" | "verifying" | "succeeded" | "denied" | "expired" | "failed" | "cancelled"
  verification_uri_complete?: string; user_code?: string; expires_at: number; interval: number
  connection_id?: string; account_id?: string; error?: string; error_kind?: string
  feishu_code?: number; scene_type?: number; app_may_exist?: boolean
}

export const FEISHU_APP = "feishu_app"
type Providers = ReturnType<typeof providerByAdapter>
const providers = () => integrationsApi.all().then(providerByAdapter)
type SpecAccount = { connection_id: string; mode: "bot" | "self"; permissions: PermissionCheck[] | null; persona: PersonaRef | null; rules: Rule[]; trigger: Trigger | null; receive: string | null; send_delay_s: number | null; send_delay_default_s: number; ai_mark?: boolean }

async function compose(c: RConnection, spec: SpecAccount, ps: Persona[], spaces: Space[], pv: Providers): Promise<ChannelAccount> {
  const account = await accountsApi.account(c.account_id)
  const { mode, permissions } = spec
  const provider = pv[c.adapter] ? { id: pv[c.adapter].id, name: pv[c.adapter].name } : { id: c.adapter, name: account.system?.name || c.adapter }
  const persona = mode === "self" ? null : spec.persona
  return {
    connection: c, account, mode, name: account.display_name || account.handle, provider, persona, personaBot: persona ? ps.find((p) => p.id === persona.id)?.bot_id ?? null : null,
    rules: spec.rules, trigger: spec.trigger, spaces, permissions, receive: spec.receive,
    sendDelay: { set: spec.send_delay_s, def: spec.send_delay_default_s },
    aiMark: spec.ai_mark ?? true,
  }
}

export const channelsApi = {
  /** every channel account with its spaces */
  accounts: async (ig?: Integrations): Promise<ChannelAccount[]> => {
    const [conns, { accounts }, spaces, ps, pv] = await Promise.all([
      accountsApi.connections(),
      get<{ accounts: SpecAccount[] }>("/channels"),
      channelsApi.spaces(),
      fetchSharedPersonas(() => channelsApi.personas()),
      ig ? Promise.resolve(providerByAdapter(ig)) : providers(),
    ])
    const specs = new Map(accounts.map((a) => [a.connection_id, a]))
    return Promise.all(conns.flatMap((c) => {
      const spec = specs.get(c.id)
      return spec ? [compose(c, spec, ps, spaces.filter((s) => s.connection_id === c.id), pv)] : []
    }))
  },
  /** one account by its connection or account id (the accounts page links with the account id) */
  account: async (id: string, ig?: Integrations): Promise<ChannelAccount | null> => {
    const [conns, ps, pv] = await Promise.all([
      accountsApi.connections(),
      fetchSharedPersonas(() => channelsApi.personas()),
      ig ? Promise.resolve(providerByAdapter(ig)) : providers(),
    ])
    const c = conns.find((x) => x.id === id || x.account_id === id)
    if (!c) return null
    const [spec, spaces] = await Promise.all([get<SpecAccount>("/channels/" + e(c.id)), channelsApi.spaces({ connection: c.id })])
    return compose(c, spec, ps, spaces, pv)
  },
  patchAccount: async (connection: string, b: { duty?: string; rules?: Rule[]; trigger?: Partial<Trigger>; persona_id?: string; send_delay_s?: number | null; ai_mark?: boolean }) => {
    const r = await patch<SpecAccount>("/channels/" + e(connection), b)
    invalidatePersonas()
    return r
  },
  /** Connect the Feishu bot and bind its default persona. */
  connectBot: async (fields: Record<string, string>, persona_id?: string) => {
    const r = await post<{ connection_id: string; account_id: string; permissions: PermissionCheck[] | null }>("/channels", { adapter: FEISHU_APP, fields, persona_id })
    invalidatePersonas()
    return r
  },
  /** “授权你本人”: the browser flow on the bot's app (merges a contact the bot already made for you into “我”) */
  userOAuth: (app_connection: string, scopes?: string[]) => post<{ url: string }>("/channels/feishu/user/oauth/start", scopes?.length ? { app_connection, scopes } : { app_connection }),
  userDevice: (app_connection: string, scopes?: string[], reauth_of?: string) => post<RDevice>("/channels/feishu/device/start", { app_connection, ...(scopes?.length ? { scopes } : {}), ...(reauth_of ? { reauth_of } : {}) }),
  userDeviceStatus: (id: string) => get<RDeviceStatus>("/channels/feishu/device/" + e(id)),

  userDeviceCancel: (id: string) => post<RDeviceStatus>("/channels/feishu/device/" + e(id) + "/cancel"),
  registrationStart: (brand: "feishu" | "lark") => post<FeishuRegistration>("/channels/feishu/registrations", { brand }),
  registrationCurrent: () => get<FeishuRegistration | null>("/channels/feishu/registrations/current"),
  registration: (id: string) => get<FeishuRegistration>("/channels/feishu/registrations/" + e(id)),
  registrationCancel: (id: string) => post<FeishuRegistration>("/channels/feishu/registrations/" + e(id) + "/cancel"),
  registrationRetry: (id: string) => post<FeishuRegistration>("/channels/feishu/registrations/" + e(id) + "/retry"),

  spaces: (p: { connection?: string; q?: string } = {}) => get<Space[]>("/spaces" + qs(p)),
  space: (id: string) => get<SpaceDetail>("/spaces/" + e(id)),
  patchSpace: async (id: string, b: SpacePatch) => {
    const r = await patch<Space>("/spaces/" + e(id), b)
    invalidatePersonas()
    return r
  },
  messages: (id: string, before?: number, limit = 30) => get<ChanMessage[]>(`/spaces/${e(id)}/messages` + qs({ before, limit })),
  toFlow: async (id: string) => {
    const r = await post<Space>(`/spaces/${e(id)}/rules/to-flow`)
    invalidatePersonas()
    return r
  },
  backToRules: async (id: string) => {
    const r = await del<Space>(`/spaces/${e(id)}/flow`)
    invalidatePersonas()
    return r
  },

  personas: () => get<Persona[]>("/personas"),
  persona: (id: string) => get<Persona>("/personas/" + e(id)),
  newPersona: async (b: PersonaInput & { name: string; bot_id: string }) => {
    const r = await post<Persona>("/personas", b)
    invalidatePersonas()
    return r
  },
  patchPersona: async (id: string, b: PersonaInput) => {
    const r = await patch<Persona>("/personas/" + e(id), b)
    invalidatePersonas()
    return r
  },
  deletePersona: async (id: string) => {
    const r = await del<{ ok: true; moved: { accounts: number; spaces: number } }>("/personas/" + e(id))
    invalidatePersonas()
    return r
  },
}

/* ───────── wording the Hub leaves to the web ───────── */
export const LEVEL: Record<Level, [string, string]> = lazy({
  public: () => [t("api:level.public"), t("api:level.publicSub")], conclusion: () => [t("api:level.conclusion"), t("api:level.conclusionSub")],
  reasoning: () => [t("api:level.reasoning"), t("api:level.reasoningSub")], never: () => [t("api:level.never"), t("api:level.neverSub")],
})
export const OUT_LABEL: Record<BasisEntry["out"], [string, string]> = lazy({
  verbatim: () => [t("api:out.verbatim"), "done"], conclusion: () => [t("api:out.conclusion"), "prop"], reasoning: () => [t("api:out.reasoning"), "idle"], blocked: () => [t("api:out.blocked"), "wait"],
})
export const SPACE_KIND: Record<string, string> = lazy({
  group: () => t("api:spaceKind.group"), topic_group: () => t("api:spaceKind.topicGroup"), dm: () => t("api:spaceKind.dm"), self_dm: () => t("api:spaceKind.selfDm"),
  channel: () => t("api:spaceKind.topicGroup"), thread: () => t("api:spaceKind.thread"), mail_thread: () => t("api:spaceKind.mailThread"), meeting: () => t("api:spaceKind.meeting"),
})
/** 实时 · 不提醒 · 屏蔽, with what each means */
export const ATTENTION: Record<Attention, [string, string]> = lazy({
  realtime: () => [t("api:attention.realtime"), t("api:attention.realtimeSub")],
  quiet: () => [t("api:attention.quiet"), t("api:attention.quietSub")],
  blocked: () => [t("api:attention.blocked"), t("api:attention.blockedSub")],
})
/** unified participation mode for a space, with what each means */
export const PARTICIPATION_MODE: Record<ParticipationMode, [string, string]> = lazy({
  active: () => [t("api:participationMode.active"), t("api:participationMode.activeSub")],
  record: () => [t("api:participationMode.record"), t("api:participationMode.recordSub")],
  off: () => [t("api:participationMode.off"), t("api:participationMode.offSub")],
})
/** how inferred items from channel traffic are handled when participation_mode is active */
export const ITEM_INTAKE: Record<ItemIntakeMode, [string, string]> = lazy({
  propose: () => [t("api:itemIntake.propose"), t("api:itemIntake.proposeSub")],
  direct: () => [t("api:itemIntake.direct"), t("api:itemIntake.directSub")],
})
/** what a bot's message becomes on your own account, with what each means */
export const BOT_NOTICES: Record<BotNotices, [string, string]> = lazy({
  auto: () => [t("api:botNotices.auto"), t("api:botNotices.autoSub")],
  item: () => [t("api:botNotices.item"), t("api:botNotices.itemSub")],
})
export const ROLE: Record<Role, [string, string]> = lazy({
  answer: () => [t("api:role.answer"), t("api:role.answerSub")], draft: () => [t("api:role.draft"), t("api:role.draftSub")],
  record: () => [t("api:role.record"), t("api:role.recordSub")], observe: () => [t("api:role.observe"), t("api:role.observeSub")],
})
export const attentionOf = (s: Pick<Space, "attention">): Attention => s.attention
export const isDm = (s: Pick<Space, "kind">) => s.kind === "dm" || s.kind === "self_dm"
/** what a list or header calls the space: a DM after the other party, your chat with yourself 你自己 */
export const spaceTitle = (s: Pick<Space, "title" | "name" | "kind" | "self_chat">) => s.title || (s.self_chat || s.kind === "self_dm" ? t("api:spaceTitle.self") : s.name || (isDm(s) ? t("api:spaceTitle.dm") : t("api:spaceTitle.group")))
export const TRIGGER_EVERYWHERE = "*", TRIGGER_ALL_DMS = "dm:*"
export const MSG_STATUS: Partial<Record<ChanMessage["status"], string>> = lazy({
  draft: () => t("api:msgStatus.draft"), pending: () => t("api:msgStatus.pending"), failed: () => t("api:msgStatus.failed"), unknown: () => t("api:msgStatus.unknown"), recalled: () => t("api:msgStatus.recalled"),
})

/* ───────── what an outbound message answers (its approval card) ───────── */
/** Evidence supplied by the failed-send decision, never inferred from its wording. */
export type SendRecoveryInfo = {
  kind: "channel_refusal" | "missing_permission"; scope: "target" | "connection"; source: string
  provider?: string; code?: string | null; rpc_code?: number | null; error?: string
  connection_id?: string; space_id?: string; requires_user_action?: boolean
  authorization_kind: "managed" | "external"; authorization_url?: string | null
  settings_href?: string; instructions?: string; external_policy_known?: boolean
}
/** The URL advertised by recovery must name this message on the current Hub. */
export const sendAuthorizationUrl = (id: string) => "/api/chan-messages/" + e(id) + "/authorization"
export const sendAuthorization = (id: string) => modReq<Proposal>("POST", sendAuthorizationUrl(id).slice(4), {})
export type ROutContext = {
  direction?: "in" | "out"
  space: { id: string; name: string; kind: string; external: boolean; member_count?: number }
  recipient?: { space_id: string; space_name: string; kind: string; member_count: number; has_external: boolean; reply_to_sender?: string | null }
  speaker?: { as_you: boolean; mode: "self" | "bot" | string; name: string }
  as_you: boolean; persona: string | null; text: string | null
  ai_mark?: boolean
  why?: string | null
  disclosure?: { verdict: string; spans?: unknown[] } | null
  burst_id?: string | null
  open_url?: string | null
  open_provider?: string | null
  reply_to: { id: string; sender: string; text: string | null; at: number } | null
  before: { id?: string; sender: string; text: string | null; at: number }[]
}
export const outContext = (id: string) => get<ROutContext>(`/chan-messages/${e(id)}/context`)
