/* Shared pieces of the channel pages (domain-model.md §1.4): a space's face (a group icon and member count, the other
 * party's avatar for a DM, “你自己” for your chat with yourself), the attention quick menu (实时 · 不提醒 · 屏蔽) and the
 * notes for settings that are on but do not apply here. Generic: nothing here knows a provider. */
import type { ReactNode } from "react"
import { cn } from "cn"
import { BanIcon, BellOffIcon, BotIcon, CheckIcon, EllipsisIcon, InfoIcon, TriangleAlertIcon } from "lucide-react"
import { DropdownMenu, DropdownMenuContent, DropdownMenuGroup, DropdownMenuItem, DropdownMenuLabel, DropdownMenuSeparator, DropdownMenuTrigger } from "@/components/ui/dropdown-menu"
import { Avatar } from "@/components/ui/avatar"
import { avatarSrc, partyActor } from "@/actor"
import { ActorAvatar } from "@/components/actor-avatar"
import { ATTENTION, SPACE_KIND, attentionOf, isDm, spaceTitle, type Attention, type ChannelAccount, type Conflict, type Space } from "@/api/channels"
import type { ConvBadge } from "@/api/conversations"
import { resolveSpaceAvatar } from "@/channels/space-avatar"
import { st } from "@/store"
import { t, useT } from "@/i18n"

/** group: group photo or initials on stable color; DM: counterpart photo/avatar or initials; self chat: your own avatar */
export function SpaceAvatar({ s, size = 32 }: { s: Space; size?: number }) {
  const res = resolveSpaceAvatar({
    id: s.id,
    kind: s.kind,
    dm: isDm(s),
    self_chat: s.self_chat,
    name: spaceTitle(s),
    avatar_url: s.avatar_url,
    counterpart: s.counterpart,
  })
  if (res.kind === "me") return <ActorAvatar actorId="me" size={size} />
  if (res.kind === "dm") {
    if (res.isBot && res.src) {
      return <Avatar name={res.name} src={res.src} seed={res.seed} size={size} shape="circle" aria-label="" className="shrink-0" />
    }
    return <ActorAvatar actor={partyActor({ id: res.partyId, name: res.name, contactKind: res.isBot ? "bot" : undefined, avatar: res.avatar })} size={size} />
  }
  return <Avatar name={res.name} src={res.src} seed={res.seed} size={size} shape="square" aria-label="" className="shrink-0" />
}

/** Decorative conversation avatar for IM sidebar rows and chat headers (real photo with initials fallback on error). */
export function ConversationAvatar({
  b,
  size = 36,
  className,
  head = false,
}: {
  b: Pick<ConvBadge, "space" | "space_id" | "name" | "kind" | "dm" | "self_chat" | "avatar_url" | "counterpart">
  size?: number
  className?: string
  head?: boolean
}) {
  const me = st.me
  const res = resolveSpaceAvatar({
    space: b.space,
    space_id: b.space_id,
    kind: b.kind,
    dm: b.dm,
    self_chat: b.self_chat,
    name: b.name,
    avatar_url: b.avatar_url,
    counterpart: b.counterpart,
  })
  const marker = head ? { "data-im-head-avatar": "" } : { "data-conversation-avatar": "" }
  if (res.kind === "me") {
    const meName = me?.name || res.name
    const meSeed = me?.avatar?.seed || me?.party_id || me?.user_id || res.seed
    return (
      <Avatar
        name={meName}
        src={avatarSrc(me?.avatar)}
        seed={meSeed}
        size={size}
        shape="circle"
        aria-label=""
        className={cn("shrink-0", className)}
        {...marker}
      />
    )
  }
  if (res.kind === "dm") {
    return (
      <Avatar
        name={res.name}
        src={res.src}
        seed={res.seed}
        size={size}
        shape="circle"
        icon={res.isBot && !res.src ? <BotIcon strokeWidth={1.75} /> : undefined}
        aria-label=""
        className={cn("shrink-0", className)}
        {...marker}
      />
    )
  }
  return (
    <Avatar
      name={res.name}
      src={res.src}
      seed={res.seed}
      size={size}
      shape="square"
      aria-label=""
      className={cn("shrink-0", className)}
      {...marker}
    />
  )
}

/** a name that never pushes the layout sideways: one line, ellipsis, full name on hover */
export function Name({ children, className }: { children: string; className?: string }) {
  return <span className={cn("block min-w-0 truncate", className)} title={children}>{children}</span>
}

/** “群 · 12 人” / “私聊” / “和自己的对话” */
export function kindLine(s: Space) {
  if (s.self_chat || s.kind === "self_dm") return SPACE_KIND.self_dm
  if (isDm(s)) return s.counterpart?.is_bot ? t("channels:bits.botDm") : SPACE_KIND.dm
  return [SPACE_KIND[s.kind] ?? t("channels:bits.group"), s.member_count ? t("channels:bits.members", { count: s.member_count }) : ""].filter(Boolean).join(" · ")
}

const ATT_ICON: Record<Attention, ReactNode> = { realtime: null, quiet: <BellOffIcon className="size-3.5" aria-hidden />, blocked: <BanIcon className="size-3.5" aria-hidden /> }
/** a small label for 不提醒 / 屏蔽 (nothing for 实时) */
export function AttentionTag({ a }: { a: Attention }) {
  if (a === "realtime") return null
  return <span className="inline-flex shrink-0 items-center gap-1 type-footnote text-muted-foreground" data-attention-tag={a}>{ATT_ICON[a]}{ATTENTION[a][0]}</span>
}

/** the quick action on a list row: hover on desktop, always there on touch */
export function AttentionMenu({ s, onPick, disabled }: { s: Space; onPick: (a: Attention) => void; disabled?: boolean }) {
  const t = useT()
  const cur = attentionOf(s)
  return (
    <DropdownMenu>
      <DropdownMenuTrigger disabled={disabled} render={<button type="button" aria-label={t("channels:bits.attentionAria", { name: spaceTitle(s) })} className="flex size-8 shrink-0 items-center justify-center rounded-lg text-muted-foreground opacity-0 transition-opacity hover:bg-accent hover:text-foreground focus-visible:opacity-100 group-hover/space:opacity-100 data-[popup-open]:opacity-100 [@media(hover:none)]:opacity-100" data-space-menu={s.id} />}>
        <EllipsisIcon className="size-4" /></DropdownMenuTrigger>
      <DropdownMenuContent align="end" className="w-60">
        <DropdownMenuGroup><DropdownMenuLabel className="type-footnote text-muted-foreground">{t("channels:bits.disturb")}</DropdownMenuLabel>
        {(Object.keys(ATTENTION) as Attention[]).map((a) => (
          <DropdownMenuItem key={a} onClick={() => a !== cur && onPick(a)} data-attention-pick={a} className="items-start">
            <span className="mt-0.5 size-4 shrink-0">{a === cur && <CheckIcon className="size-4" />}</span>
            <span className="min-w-0"><span className="block">{ATTENTION[a][0]}</span><span className="block type-footnote text-muted-foreground">{ATTENTION[a][1]}</span></span>
          </DropdownMenuItem>))}</DropdownMenuGroup>
        <DropdownMenuSeparator />
        <DropdownMenuItem onClick={() => { location.hash = "#/channels/space/" + s.id }}>
          <span className="size-4 shrink-0" />{t("channels:bits.openSettings")}</DropdownMenuItem>
      </DropdownMenuContent>
    </DropdownMenu>
  )
}

/** settings that are on but do not apply here, next to the setting (conflict) or what still applies (info) */
export function Conflicts({ items, keys, className }: { items?: Conflict[]; keys: string[]; className?: string }) {
  const xs = (items ?? []).filter((c) => keys.includes(c.key))
  if (!xs.length) return null
  return (
    <div className={cn("mt-2 flex flex-col gap-1 anim-in", className)}>
      {xs.map((c, n) => (
        <div key={n} className={cn("flex items-start gap-1.5 rounded-lg px-3 py-2 type-footnote", c.level === "conflict" ? "bg-attention/10 text-foreground" : "bg-muted/60 text-muted-foreground")} data-conflict={c.key} data-conflict-level={c.level}>
          {c.level === "conflict" ? <TriangleAlertIcon className="mt-px size-3.5 shrink-0 text-attention" aria-hidden /> : <InfoIcon className="mt-px size-3.5 shrink-0" aria-hidden />}
          <span className="min-w-0 break-words">{c.text}</span>
        </div>))}
    </div>
  )
}

/** what Steve does in a space, in a few words: the attention first (不提醒 / 屏蔽 stop the rest), then 只记录, then the role
 *  with the identity it speaks as */
export function doingLine(s: Space, a: ChannelAccount | null) {
  const att = attentionOf(s)
  if (att === "blocked") return t("channels:list.doing.blocked")
  if (att === "quiet") return t("channels:list.doing.quiet")
  if (s.participation_mode === "off") return t("channels:list.doing.off")
  if (s.participation_mode === "record" || s.role === "record") return t("channels:list.doing.record")
  if (s.role === "observe") return t("channels:list.doing.observe")
  const self = (s.voice?.mode ?? a?.mode) === "self"
  const who = s.persona?.name ?? a?.persona?.name ?? t("channels:word.defaultPersona")
  // in a group, rules that only act when you are @-mentioned (or in a private chat) record the rest
  const onMention = s.kind !== "dm" && onlyOnMention(s.effective_rules)
  if (self) return t(onMention ? "channels:list.doing.draftSelfMention" : "channels:list.doing.draftSelf")
  if (onMention) return t(s.role === "draft" ? "channels:list.doing.draftMention" : "channels:list.doing.answerMention", { who })
  return t(s.role === "draft" ? "channels:list.doing.draft" : "channels:list.doing.answer", { who })
}

/** every rule that speaks (reply / draft / item / handoff) is for a mention or a private chat only */
export function onlyOnMention(rules: { when: { kind: string }; act: string }[] | null | undefined) {
  const speaking = (rules ?? []).filter((r) => r.act !== "record")
  return speaking.length > 0 && speaking.every((r) => ["mention", "mention_or_dm", "dm", "reply_to_me"].includes(r.when.kind))
}
