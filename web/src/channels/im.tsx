/* 对话 › a channel (#706): the IM conversations of one channel account, read the way an IM reads them. The channel
 * tabs lead from Steve to each IM platform you see; a platform with your own account and a bot switches identity in
 * its tab. On a wide screen the chats are listed beside the open one, on a phone one after the other. A conversation
 * is the chat's record (#243) laid out as the chat itself: your messages on the right (those Steve sent as you too),
 * everyone else on the left with face and name once per run, a run of messages past retention folded into one line,
 * and what Steve did with a message only when it changes something for you. Read here; said there. */
import { memo, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, type ReactNode } from "react"
import { cn } from "cn"
import { ArrowLeftIcon, ChevronDownIcon, ExternalLinkIcon, MessagesSquareIcon, MoreHorizontalIcon, UserIcon, UsersIcon } from "lucide-react"
import { conversationsApi, type ChannelEntry, type ConvBadge, type ConvRecord, type ConvRow, type ConvState } from "@/api/conversations"
import { partyActor } from "@/actor"
import { ChannelMessageBody } from "@/channels/message-body"
import { OpenInSourceApp, openable, openInApp, openInSourceAppLabel } from "@/channels/open-in-app"
import { ChatRail, RailToggle, StepsBlock, type ProcessMemory } from "@/chat2"
import { Hero } from "@/chat-view"
import { ActorAvatar } from "@/components/actor-avatar"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuTrigger } from "@/components/ui/dropdown-menu"
import { Spinner } from "@/components/ui/spinner"
import { useOpenDecisions } from "@/data/sync"
import { t as tr, useT } from "@/i18n"
import { hm as clock } from "@/i18n/format"
import { DESKTOP_LG_BREAKPOINT_PX } from "@/item-workbench/constants"
import { useDesktopLayout } from "@/item-workbench/state"
import { MineButton, useMe } from "@/mine"
import { discardOut, st, tm, useHubEvents, useShellSelector, type Msg } from "@/store"
import { handlingWorthSaying, imTimeline, type ImItem } from "@/thread/channel-record"
import { ConversationDraft, HandlingLine, ImReadOnly, OlderRecords, outStatusLabel, useChannels, useConversation } from "@/thread/conversations"
import { dayLabel } from "@/thread/history-panel"
import { Empty, go, SearchField } from "@/ui"
import { Select } from "@/view-shared"

/* ───────── the channel tabs ───────── */

/** one IM platform's tab: its identities (your account, a bot) and their unread conversations together */
type Platform = { provider: string; entries: ChannelEntry[]; unread: number }
function platformsOf(channels: readonly ChannelEntry[]): Platform[] {
  const out: Platform[] = []
  for (const c of channels) {
    const p = out.find((x) => x.provider === c.provider)
    if (p) { p.entries.push(c); p.unread += c.unread } else out.push({ provider: c.provider, entries: [c], unread: c.unread })
  }
  return out
}

/** where each platform's tab leads: the identity you used there last */
const LAST_KEY = "steve.im.identity"
const lastIdentity = (provider: string): string | null => { try { return JSON.parse(localStorage.getItem(LAST_KEY) ?? "{}")[provider] ?? null } catch { return null } }
const rememberIdentity = (provider: string, connection: string) => {
  try { const all = JSON.parse(localStorage.getItem(LAST_KEY) ?? "{}"); all[provider] = connection; localStorage.setItem(LAST_KEY, JSON.stringify(all)) } catch { /* private mode: the first identity it is */ }
}

/** 对话's tabs (#706): Steve, then one per IM platform you see, named `platform · identity`. Links, not a selection:
 *  a tab always leads where it says. `current`: "steve", or the channel account (connection) open now */
export function ChannelTabs({ channels, current, className }: { channels?: readonly ChannelEntry[]; current: string; className?: string }) {
  const t = useT()
  if (!channels?.length) return null
  const platforms = platformsOf(channels)
  return (
    <nav aria-label={t("thread:conv.channels")} className={cn("flex w-full shrink-0 items-center gap-5 overflow-x-auto [scrollbar-width:none]", className)} data-channel-tabs>
      <Tab href="#/" on={current === "steve"} channel="steve">{st.bots.steve?.n ?? "Steve"}</Tab>
      {platforms.map((p) => {
        const here = p.entries.find((c) => c.connection === current)
        if (here) rememberIdentity(p.provider, here.connection)
        const shown = here ?? p.entries.find((c) => c.connection === lastIdentity(p.provider)) ?? p.entries[0]
        return (
          <span key={p.provider} className="flex shrink-0 items-center" data-channel-platform={p.provider}>
            <Tab href={"#/im/" + encodeURIComponent(shown.connection)} on={!!here} channel={shown.connection} count={p.unread}
              title={t(shown.mode === "self" ? "thread:conv.channelSelf" : "thread:conv.channelBot", { provider: p.provider, name: shown.name })}>
              {p.provider} · {shown.name}
            </Tab>
            {p.entries.length > 1 && <DropdownMenu>
              <DropdownMenuTrigger render={<button type="button" aria-label={t("thread:conv.switchIdentity")} className="-mb-px ml-0.5 inline-flex h-10 cursor-pointer items-center border-b-2 border-transparent px-0.5 text-tertiary hover:text-foreground" data-channel-identity />}>
                <ChevronDownIcon className="size-3.5" />
              </DropdownMenuTrigger>
              <DropdownMenuContent align="start" className="min-w-52">
                {p.entries.map((c) => <DropdownMenuItem key={c.connection} onClick={() => { rememberIdentity(p.provider, c.connection); go("#/im/" + encodeURIComponent(c.connection)) }} data-channel-identity-option={c.connection}>
                  {c.mode === "self" ? <UserIcon /> : <MessagesSquareIcon />}
                  <span className="min-w-0 flex-1 truncate">{c.name}</span>
                  <span className="shrink-0 type-footnote text-tertiary">{t(c.mode === "self" ? "thread:conv.identitySelf" : "thread:conv.identityBot")}</span>
                </DropdownMenuItem>)}
              </DropdownMenuContent>
            </DropdownMenu>}
          </span>
        )
      })}
    </nav>
  )
}

function Tab({ href, on, channel, count, title, children }: { href: string; on: boolean; channel: string; count?: number; title?: string; children: ReactNode }) {
  const t = useT()
  return (
    <a href={href} aria-current={on ? "page" : undefined} title={title} data-channel={channel}
      className={cn("-mb-px inline-flex h-10 shrink-0 items-center gap-1.5 border-b-2 type-callout transition-colors",
        on ? "border-foreground font-medium text-foreground" : "border-transparent text-muted-foreground hover:text-foreground")}>
      <span>{children}</span>
      {!!count && <span className="type-footnote tabular-nums text-tertiary" aria-label={t("thread:conv.unread", { count })} data-channel-unread={count}>{count}</span>}
    </a>
  )
}

/* ───────── the page ───────── */

/** `#/im/<connection>` (its chats) or `#/c/<space>` (one chat, its account's chats beside it) */
export default function ImPage({ connection, space }: { connection?: string; space?: string }) {
  const t = useT()
  const { channels, error: channelsError, retry } = useChannels()
  useShellSelector(() => st.bots.steve)
  const conversation = useConversation(space)
  /* `#/im` alone: the first channel account you see */
  const account = connection ?? conversation.data?.badge.connection ?? (space ? undefined : channels?.[0]?.connection)
  const desktop = useDesktopLayout(DESKTOP_LG_BREAKPOINT_PX)
  /* an account no longer seen: back to Steve rather than an empty page */
  useEffect(() => { if (connection && channels && !channels.some((c) => c.connection === connection)) go("#/") }, [connection, channels])
  return (
    <div className="flex h-full min-h-0 overflow-hidden text-foreground" data-chat-page data-im-page data-chat-conversation={space?.replace(/^chan:/, "")}
      data-chat-conversation-ready={space ? !!conversation.data && !conversation.loading && !conversation.error : undefined}>
      <div className="relative flex min-w-0 flex-1 flex-col">
        <header className="flex h-13 shrink-0 items-center gap-2 border-b border-border/70 px-3 sm:px-5" data-chat-header>
          <MineButton />
          <Hero />
          <div className="flex-1" />
          <RailToggle />
        </header>
        {channelsError && <div role="alert" className="flex items-center gap-2 px-4 type-footnote text-destructive sm:px-6">{channelsError}<Button size="xs" variant="ghost" onClick={retry}>{t("common:action.retry")}</Button></div>}
        <ChannelTabs channels={channels} current={account ?? ""} className="border-b border-border/60 px-4 sm:px-6" />
        <div className="flex min-h-0 flex-1">
          {(desktop || !space) && <ConversationList connection={account} current={space} className={desktop ? "w-80 shrink-0 border-r border-border/60" : "min-w-0 flex-1"} />}
          {(desktop || space) && (space
            ? <ImConversation space={space} conversation={conversation} back={desktop ? undefined : "#/im/" + encodeURIComponent(account ?? "")} />
            : <div className="flex min-w-0 flex-1 items-center justify-center" data-im-empty><Empty icon={<MessagesSquareIcon />} title={t("thread:conv.pickOne")} /></div>)}
        </div>
      </div>
      <ChatRail />
    </div>
  )
}

/* ───────── the list of chats ───────── */

const kindLabel = (b: Pick<ConvBadge, "dm" | "member_count">) => (b.dm ? tr("thread:conv.dm") : b.member_count ? tr("thread:conv.groupMembers", { count: b.member_count }) : tr("thread:conv.group"))

/** one account's chats: search, which ones (not closed by default), each with its last line, time and new messages.
 *  Closing a chat only folds it out of your list; the chat and its record stay */
function ConversationList({ connection, current, className }: { connection?: string; current?: string; className?: string }) {
  const t = useT()
  const [query, setQuery] = useState("")
  const [state, setState] = useState<ConvState>("open")
  const [rows, setRows] = useState<ConvRow[]>([])
  const [next, setNext] = useState<number | null>(null)
  const [loading, setLoading] = useState(true)
  const [error, setError] = useState("")
  const [busy, setBusy] = useState<string | null>(null)
  const request = useRef(0), alive = useRef(true)
  useEffect(() => { alive.current = true; return () => { alive.current = false } }, [])
  const scope = st.workspace?.id
  /* a write that finishes after the list went away (another workspace, another page) does nothing more */
  const live = () => alive.current && st.workspace?.id === scope
  const load = useCallback((offset = 0) => {
    const id = ++request.current
    setLoading(true); setError("")
    conversationsApi.page(query, state, offset, connection ?? "").then((r) => {
      if (id !== request.current || st.workspace?.id !== scope) return
      setRows((old) => (offset ? [...old, ...r.conversations.filter((x) => !old.some((y) => y.space === x.space))] : r.conversations))
      setNext(r.has_more ? r.next_offset ?? offset + r.conversations.length : null)
    }).catch((e) => { if (id === request.current) setError(e?.message || tr("thread:conv.loadFailed")) })
      .finally(() => { if (id === request.current) setLoading(false) })
  }, [query, state, connection, scope])
  /* a write that finishes later refreshes the list as it is filtered then, not as it was when the write began */
  const latestLoad = useRef(load); latestLoad.current = load
  useEffect(() => {
    const timer = setTimeout(() => load(), query ? 180 : 0)
    return () => { clearTimeout(timer); request.current++ }
  }, [load, query])
  /* a new message moves its chat to the top and counts it: the list follows quietly */
  useHubEvents(["chan_message", "space", "patch"], () => load(), 800, { maxWait: 4000 })
  const setClosed = async (space: string, closed: boolean) => {
    const hash = location.hash
    setBusy(space); setError("")
    try {
      await conversationsApi.preference(space, closed)
      if (!live()) return
      if (closed && current === space && location.hash === hash) go("#/im/" + encodeURIComponent(connection ?? ""))
      latestLoad.current()
    } catch (e) { if (live()) setError(e instanceof Error ? e.message : tr("thread:conv.saveFailed")) }
    finally { if (live()) setBusy(null) }
  }
  const open = async (r: ConvRow) => {
    const hash = location.hash
    if (r.closed) {
      setBusy(r.space); setError("")
      try { await conversationsApi.preference(r.space, false) } catch (e) { if (live()) setError(e instanceof Error ? e.message : tr("thread:conv.restoreFailed")); return } finally { if (live()) setBusy(null) }
    }
    if (live() && location.hash === hash) go("#/c/" + r.space)
  }
  return (
    <aside className={cn("flex min-h-0 flex-col", className)} aria-label={t("thread:conv.list")} data-conversation-list>
      <div className="flex shrink-0 items-center gap-1 px-3 pb-2 pt-3">
        <SearchField size="sm" className="min-w-0 flex-1" aria-label={t("thread:conv.search")} placeholder={t("thread:conv.searchPlaceholder")} value={query} onChange={(e) => setQuery(e.target.value)} />
        <Select quiet testId="conv-state" label={t("thread:conv.stateLabel")} value={state} onChange={(v) => setState(v as ConvState)}
          options={(["open", "closed", "all", "replied"] as const).map((k) => ({ v: k, l: t(`thread:conv.state.${k}`) }))} />
      </div>
      {error && <div role="alert" className="flex items-center gap-2 px-4 pb-2 type-footnote text-destructive">{error}<Button size="xs" variant="ghost" onClick={() => load()}>{t("common:action.retry")}</Button></div>}
      <div className="min-h-0 flex-1 overflow-y-auto overscroll-contain px-2 pb-6" aria-busy={loading}>
        {rows.map((r) => <ConversationRow key={r.space} r={r} on={r.space === current} busy={busy !== null} onOpen={() => void open(r)} onClosed={(v) => void setClosed(r.space, v)} />)}
        {!rows.length && !loading && !error && <Empty icon={<MessagesSquareIcon />} title={query || state === "replied" ? t("thread:conv.noMatch") : state === "closed" ? t("thread:conv.noClosed") : t("thread:conv.none")} />}
        {loading && !rows.length && <p role="status" className="flex items-center justify-center gap-2 py-6 type-footnote text-tertiary"><Spinner className="size-3.5" />{t("thread:conv.loading")}</p>}
        {next !== null && <Button className="mt-2 w-full" variant="ghost" size="sm" disabled={loading} onClick={() => load(next)}>{t("thread:conv.more")}</Button>}
      </div>
    </aside>
  )
}

const ConversationRow = memo(function ConversationRow({ r, on, busy, onOpen, onClosed }: { r: ConvRow; on: boolean; busy: boolean; onOpen: () => void; onClosed: (closed: boolean) => void }) {
  const t = useT()
  const I = r.dm ? UserIcon : UsersIcon
  return (
    <div className={cn("group/row relative flex min-w-0 items-center rounded-lg transition-colors", on ? "bg-accent" : "hover:bg-accent/60")} data-conversation-row={r.space} aria-current={on ? "true" : undefined}>
      <button type="button" disabled={busy} onClick={onOpen} className="flex min-w-0 flex-1 cursor-pointer items-center gap-3 px-2.5 py-2.5 text-left disabled:opacity-60"
        aria-label={r.closed ? t("thread:conv.restoreOpen", { name: r.name }) : t("thread:conv.openNamed", { name: r.name })}>
        <span className="flex size-9 shrink-0 items-center justify-center rounded-full bg-muted text-tertiary" aria-hidden><I className="size-4" strokeWidth={1.75} /></span>
        <span className="flex min-w-0 flex-1 flex-col">
          <span className="flex min-w-0 items-baseline gap-2">
            <span className={cn("min-w-0 flex-1 truncate type-callout", r.unread ? "font-semibold text-foreground" : "font-medium text-foreground/90")}>{r.name}</span>
            {r.last > 0 && <time className="shrink-0 type-footnote tabular-nums text-tertiary" dateTime={new Date(r.last).toISOString()} data-conversation-last>{tm(r.last)}</time>}
          </span>
          <span className="flex min-w-0 items-center gap-2">
            <span className="min-w-0 flex-1 truncate type-footnote text-muted-foreground">{r.closed ? t("thread:conv.rowMetaClosed", { provider: r.provider, kind: kindLabel(r) }) : r.last_text || t("thread:conv.noPreview")}</span>
            {!!r.unread && <Badge tone="info" count={r.unread} aria-label={t("thread:conv.unread", { count: r.unread })} data-conversation-unread={r.unread} />}
          </span>
        </span>
      </button>
      <DropdownMenu>
        <DropdownMenuTrigger render={<Button variant="ghost" size="icon-xs" className="absolute right-1.5 top-1.5 text-muted-foreground opacity-0 transition-opacity group-hover/row:opacity-100 focus-visible:opacity-100 data-[popup-open]:opacity-100 [@media(hover:none)]:hidden" aria-label={t("common:action.more")} data-conversation-menu={r.space} />}>
          <MoreHorizontalIcon />
        </DropdownMenuTrigger>
        <DropdownMenuContent align="end" className="min-w-36">
          <DropdownMenuItem disabled={busy} onClick={() => onClosed(!r.closed)} data-conversation-close={r.closed ? "restore" : "close"}>
            {r.closed ? t("thread:conv.restore") : t("thread:conv.closeConversation")}
          </DropdownMenuItem>
        </DropdownMenuContent>
      </DropdownMenu>
    </div>
  )
})

/* ───────── one chat ───────── */

/** how far from the end still counts as reading the latest: new messages keep it in view */
const STICK_PX = 80

function ImConversation({ space, conversation, back }: { space: string; conversation: ReturnType<typeof useConversation>; back?: string }) {
  const t = useT()
  const { data, error, loading, reload, older, loadingOlder } = conversation
  const me = useMe()?.party_id ?? null
  const openDecisions = useOpenDecisions()
  const spaceId = space.replace(/^chan:/, "")
  /* Steve's processing of a message it answered: the turn that answered the message's own turn */
  const answers = useMemo(() => answersOf(data?.msgs ?? [], data?.records ?? []), [data])
  const decisionIds = useMemo(() => new Set([
    ...[...data?.raw.values() ?? []].flatMap((m) => m.meta?.chan_out?.decision ? [String(m.meta.chan_out.decision)] : []),
    ...(data?.records ?? []).flatMap((r) => [r.out?.decision, r.handling?.decision].filter((d): d is string => !!d)),
  ]), [data?.raw, data?.records])
  /* an open `tier === "draft"` decision is rendered once by <ConversationDraft>; omit its duplicate draft record */
  const ownedDrafts = useMemo(() => {
    const decisions = new Set<string>(), subjects = new Set<string>()
    for (const d of openDecisions) {
      if (d.tier === "draft" && (d.space_id === spaceId || decisionIds.has(d.id))) {
        decisions.add(d.id)
        if (d.subject_id) subjects.add(d.subject_id)
      }
    }
    return { decisions, subjects }
  }, [openDecisions, spaceId, decisionIds])
  const items = useMemo(() => {
    if (!data) return []
    const visible = ownedDrafts.decisions.size
      ? data.records.filter((r) => !(r.direction === "out" && r.out?.status === "draft" && ((r.out.decision && ownedDrafts.decisions.has(r.out.decision)) || ownedDrafts.subjects.has(r.id))))
      : data.records
    return imTimeline(visible, me)
  }, [data, me, ownedDrafts])
  const memory = useMemo<ProcessMemory>(() => new Map(), [space])
  const badge = data?.badge, provider = badge?.open_provider ?? badge?.provider
  const scroller = useRef<HTMLDivElement>(null), stuck = useRef(true), fromEnd = useRef(0), prepending = useRef(false)
  /* the newest at the bottom; reading the latest stays there as messages or async draft context arrive; an earlier page keeps your place */
  useLayoutEffect(() => {
    const el = scroller.current
    if (!el) return
    if (prepending.current) { el.scrollTop = el.scrollHeight - fromEnd.current; prepending.current = false }
    else if (stuck.current) el.scrollTop = el.scrollHeight
  }, [items])
  useEffect(() => {
    stuck.current = true
    const el = scroller.current, inner = el?.firstElementChild
    if (!el || !inner) return
    const ro = new ResizeObserver(() => {
      if (!prepending.current && stuck.current) el.scrollTop = el.scrollHeight
    })
    ro.observe(inner); ro.observe(el)
    return () => ro.disconnect()
  }, [space])
  const onScroll = () => {
    const el = scroller.current
    if (!el) return
    fromEnd.current = el.scrollHeight - el.scrollTop
    stuck.current = el.scrollHeight - el.scrollTop - el.clientHeight < STICK_PX
  }
  const earlier = () => { prepending.current = true; older() }
  /* closing folds the chat out of your list (the chat and its record stay); its account's list is where you land */
  const [closing, setClosing] = useState(false), [closeError, setCloseError] = useState("")
  const close = async () => {
    const hash = location.hash
    setClosing(true); setCloseError("")
    try {
      await conversationsApi.preference(space, true)
      if (location.hash === hash) go("#/im/" + encodeURIComponent(badge?.connection ?? ""))
    } catch (e) { setCloseError(e instanceof Error ? e.message : tr("thread:conv.saveFailed")) }
    finally { setClosing(false) }
  }
  return (
    <section className="flex min-w-0 flex-1 flex-col" aria-label={badge?.name} data-im-conversation={space}>
      <div className="flex h-12 shrink-0 items-center gap-2 border-b border-border/60 px-3 sm:px-5" data-im-head>
        {back && <Button variant="ghost" size="icon-sm" className="-ml-1 text-muted-foreground" aria-label={t("thread:conv.backToList")} onClick={() => go(back)} data-im-back><ArrowLeftIcon /></Button>}
        <div className="flex min-w-0 flex-1 items-baseline gap-2">
          <span className="min-w-0 truncate type-headline" title={badge?.name}>{badge?.name}</span>
          {badge && <span className="shrink-0 type-footnote text-tertiary">{kindLabel(badge)}</span>}
          {badge?.has_external && <span className="shrink-0 type-footnote text-attention">{t("thread:conv.external")}</span>}
        </div>
        {badge && <OpenInSourceApp url={badge.open_url} provider={badge.open_provider ?? badge.provider} compact />}
        {badge && <DropdownMenu>
          <DropdownMenuTrigger render={<Button variant="ghost" size="icon-sm" className="text-muted-foreground" aria-label={t("common:action.more")} data-im-menu />}><MoreHorizontalIcon /></DropdownMenuTrigger>
          <DropdownMenuContent align="end" className="min-w-36">
            <DropdownMenuItem disabled={closing} onClick={() => void close()} data-im-close>{t("thread:conv.closeConversation")}</DropdownMenuItem>
          </DropdownMenuContent>
        </DropdownMenu>}
      </div>
      {closeError && <p role="alert" className="px-4 pt-2 type-footnote text-destructive sm:px-6">{closeError}</p>}
      <div ref={scroller} onScroll={onScroll} className="min-h-0 flex-1 overflow-y-auto overflow-x-hidden overscroll-contain" data-chat-scroll>
        <div className="mx-auto flex w-full max-w-[820px] flex-col px-4 pb-8 pt-4 sm:px-6" data-im-timeline>
          {data && <OlderRecords more={!!data.next} loading={loadingOlder} onMore={earlier} />}
          {loading && !data && <p role="status" className="flex items-center justify-center gap-2 py-6 type-callout text-muted-foreground" data-conv-loading><Spinner className="size-3.5" />{t("common:state.loading")}</p>}
          {error && <div role="alert" className="flex flex-wrap items-center justify-center gap-2 py-3 type-callout text-destructive" data-conv-error><span>{t("pages:chat.loadFailed")}</span><Button size="sm" variant="outline" onClick={reload} data-conv-retry>{t("common:action.retry")}</Button></div>}
          {!loading && !error && data === null && <div className="py-16 text-center type-body text-muted-foreground" data-conv-missing>{t("pages:chat.missing")}</div>}
          {items.map((x, n) => {
            const draftOwned = x.k === "msg" && x.r.handling?.state === "drafted" && !!x.r.handling.decision && ownedDrafts.decisions.has(x.r.handling.decision)
            return <ImRow key={x.k === "msg" ? x.r.id : `${x.k}:${n}`} item={x} provider={provider} answer={x.k === "msg" ? answers.get(x.r.id) : undefined} memory={memory} last={n === items.length - 1} hideDraftHandling={draftOwned} />
          })}
          {data && <div className="mt-6 empty:hidden"><ConversationDraft conv={space} decisionIds={decisionIds} provider={provider} /></div>}
        </div>
      </div>
      {badge && <div className="mx-auto w-full max-w-[820px] shrink-0 px-4 pb-[76px] pt-2 sm:px-6 md:pb-4" data-chat-input><ImReadOnly b={badge} /></div>}
    </section>
  )
}

/** a received message's id → Steve's turn that answered it (the turn right after the one the message was handed in) */
function answersOf(msgs: readonly Msg[], records: readonly { id: string; turn: string | null; direction: "in" | "out" }[]): Map<string, Msg> {
  const out = new Map<string, Msg>()
  const at = new Map(msgs.map((m, i) => [m.id, i]))
  for (const r of records) {
    if (r.direction !== "in" || !r.turn) continue
    const i = at.get(r.turn)
    const answer = i === undefined ? undefined : msgs.slice(i + 1).find((m) => m.k === "steve")
    if (answer && (answer.steps || answer.stopped)) out.set(r.id, answer)
  }
  return out
}

const ImRow = memo(function ImRow({ item, provider, answer, memory, last, hideDraftHandling }: { item: ImItem; provider?: string | null; answer?: Msg; memory: ProcessMemory; last: boolean; hideDraftHandling?: boolean }) {
  const t = useT()
  if (item.k === "day") return <div className="my-5 flex items-center gap-4 type-label text-tertiary" data-chat-day><span className="h-px flex-1 bg-border/70" /><span>{dayLabel(item.at)}</span><span className="h-px flex-1 bg-border/70" /></div>
  if (item.k === "purged") return <p className="my-3 text-center type-footnote text-tertiary" title={`${clock(item.first)}–${clock(item.last)}`} data-im-purged={item.count}>{t("thread:conv.purged", { count: item.count })}</p>
  const { r, mine, head, asYou } = item
  const name = r.sender.name || t("thread:who.someone")
  const href = openable(r.open_url)
  return (
    <div className={cn("group/im relative flex min-w-0 gap-2.5", mine ? "flex-row-reverse" : "flex-row", head ? "mt-4" : "mt-1")} data-msg={r.id} data-record={r.direction} data-im-side={mine ? "me" : "them"}>
      {!mine && <div className="w-8 shrink-0">{head && (r.direction === "out" && !r.sender.party_id
        ? <ActorAvatar actorId="steve" name={name} size={32} />
        : <ActorAvatar actor={partyActor({ id: r.sender.party_id, name, avatar: r.sender.avatar })} size={32} />)}</div>}
      <div className={cn("flex min-w-0 max-w-[min(640px,82%)] flex-col gap-1", mine ? "items-end" : "items-start")}>
        {head && <div className={cn("flex items-baseline gap-2 px-1 type-footnote", mine && "flex-row-reverse")} data-im-sender>
          {!mine && <span className="font-medium text-foreground/80">{name}</span>}
          <time className="tabular-nums text-tertiary" dateTime={new Date(r.created).toISOString()}>{clock(r.created)}</time>
          {r.history && <span className="text-tertiary">{t("thread:record.history")}</span>}
        </div>}
        <div className={cn("min-w-0 max-w-full rounded-2xl px-3.5 py-2", mine ? "rounded-tr-md bg-primary/10" : "rounded-tl-md bg-muted/70", !head && (mine ? "rounded-tr-2xl" : "rounded-tl-2xl"))}
          title={head ? undefined : clock(r.created)} data-im-bubble>
          <LongFold><ChannelMessageBody message={r} provider={r.open_provider ?? provider} /></LongFold>
        </div>
        {asYou && <span className="px-1 type-footnote text-tertiary" data-im-as-you>{t("thread:conv.asYou", { name: st.bots.steve?.n ?? "Steve" })}</span>}
        {!hideDraftHandling && handlingWorthSaying(r.handling?.state, mine) && <HandlingLine h={r.handling} side={mine ? "end" : "start"} />}
        {r.out && <ImOutStatus out={r.out} side={mine ? "end" : "start"} />}
        {answer && <div className="w-full min-w-0 max-w-[640px] pt-1" data-im-process><StepsBlock m={answer} memory={memory} /></div>}
      </div>
      {href && <Button variant="ghost" size="icon-xs" title={openInSourceAppLabel(r.open_provider ?? provider, href)} aria-label={openInSourceAppLabel(r.open_provider ?? provider, href)}
        className={cn("mt-6 self-start text-tertiary opacity-0 transition-opacity group-hover/im:opacity-100 focus-visible:opacity-100", last && "[@media(hover:none)]:opacity-100")}
        onClick={() => openInApp(href)} data-open-in-app><ExternalLinkIcon /></Button>}
    </div>
  )
})

/** Outbound delivery state under a channel message; drafts waiting in 待处理 can be discarded here or reviewed there. */
function ImOutStatus({ out, side }: { out: NonNullable<ConvRecord["out"]>; side: "start" | "end" }) {
  const t = useT()
  const [closed, setClosed] = useState(false)
  const decision = out.decision ?? undefined
  const busy = useShellSelector(() => !!decision && st.pendingActions.has("decision:" + decision))
  /* a new state from the Hub replaces what a local click assumed */
  useEffect(() => setClosed(false), [out.status, decision])
  /* only a draft can be assumed closed: whatever the Hub says past it wins over a late click */
  const shown = closed && out.status === "draft" ? "discarded" : out.status
  if (shown === "sent") return null
  const note = (
    <span className={cn("type-footnote", shown === "failed" || shown === "disconnected" ? "text-destructive" : "text-tertiary")} data-chan-out={shown}>
      {outStatusLabel(shown)}{out.error ? ` · ${out.error}` : ""}
    </span>
  )
  if (shown !== "draft" || !decision) return <div className="px-1">{note}</div>
  const discard = async () => { if (await discardOut(decision)) setClosed(true) }
  return (
    <div className={cn("flex flex-wrap items-center gap-2 px-1", side === "end" && "justify-end")} data-chan-out-decision={decision}>
      {note}
      <Button size="xs" variant="ghost" className="text-muted-foreground" disabled={busy} onClick={() => void discard()} data-chan-out-discard>{t("thread:chanOut.discard")}</Button>
      <Button size="xs" variant="outline" disabled={busy} onClick={() => go("#/inbox")} data-chan-out-review>{t("thread:record.open")}</Button>
    </div>
  )
}

/** a message taller than this folds to it (an alert dump, a long log), with the way to the rest */
const LONG_FOLD_PX = 320

function LongFold({ children }: { children: ReactNode }) {
  const t = useT()
  const inner = useRef<HTMLDivElement>(null)
  const [long, setLong] = useState(false), [open, setOpen] = useState(false)
  useLayoutEffect(() => {
    const el = inner.current
    if (!el) return
    const measure = () => setLong(el.scrollHeight > LONG_FOLD_PX + 1)
    measure()
    const ro = new ResizeObserver(measure); ro.observe(el)
    return () => ro.disconnect()
  }, [])
  return <>
    <div ref={inner} className={cn(long && !open && "overflow-hidden [mask-image:linear-gradient(to_bottom,black_75%,transparent)]")} style={long && !open ? { maxHeight: LONG_FOLD_PX } : undefined}>{children}</div>
    {long && <button type="button" className="mt-1 type-footnote text-muted-foreground hover:text-foreground" aria-expanded={open} onClick={() => setOpen(!open)} data-im-fold>
      {open ? t("thread:conv.foldLess") : t("thread:conv.foldMore")}
    </button>}
  </>
}
