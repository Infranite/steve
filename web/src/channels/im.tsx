/* 对话 › a channel (#706): the IM conversations of one channel account, read the way an IM reads them. The channel
 * tabs lead from Steve to each IM platform you see; a platform with your own account and a bot switches identity in
 * its tab. On a wide screen the chats are listed beside the open one, on a phone one after the other. A conversation
 * is the chat's record (#243) laid out as the chat itself: your messages on the right (those Steve sent as you too),
 * everyone else on the left with face and name once per run, a run of messages past retention folded into one line,
 * and what Steve did with a message only when it changes something for you. Read here; said there. */
import { memo, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, type ReactNode } from "react"
import { cn } from "cn"
import { ArrowLeftIcon, ChevronDownIcon, ExternalLinkIcon, MessagesSquareIcon, MoreHorizontalIcon, UserIcon } from "lucide-react"
import { ConversationAvatar } from "@/channels/space-bits"
import { sameOriginPartyAvatar } from "@/channels/space-avatar"
import { conversationsApi, type ChannelEntry, type ConvBadge, type ConvRecord, type ConvRow, type ConvState, type RecordAroundFallback } from "@/api/conversations"
import { partyActor } from "@/actor"
import { ChannelMessageBody, isStandaloneCardMessage } from "@/channels/message-body"
import { activeFocusFallback, isOwnedDraftAnchor, isOwnedDraftRecord } from "@/channels/conversation-link"
import { OpenInSourceApp, openable, openInApp, openInSourceAppLabel } from "@/channels/open-in-app"
import { RailToggle, SpaceLiveSteps, StepsBlock, type ProcessMemory } from "@/chat2"
import { resolveTodayTz } from "@/calendar/model"
import { ChatRightRail } from "@/thread/chat-right-rail"
import { useSpaceLive } from "@/data/live"
import { CHAT_COLUMN_MAX_W, ChatHeaderBar } from "@/chat-view"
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
import { useMe } from "@/mine"
import { discardOut, st, tm, useHubEvents, useShellSelector, useUserTimezone, type Msg } from "@/store"
import { answersOf, canStopHandling, conversationPreview, handlingWorthSaying, imTimeline, outStatusText, pendingStatusLabel, shouldAutoLoadOlder, shouldStayPinnedBottom, type ImItem } from "@/thread/channel-record"
import { ConversationDraft, HandlingLine, ImReadOnly, NewerRecords, OlderRecords, outStatusLabel, READ_EV, useChannels, useConversation, useUndoCountdown } from "@/thread/conversations"
import { dayLabel } from "@/thread/history-panel"
import { Empty, go, SearchField, useScrollMore } from "@/ui"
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

const CHANNEL_SCROLL_FADE_PX = 24
/** Bottom clearance for run-end hover-revealed time/action metadata (`mb-4` 16px + >=12px sibling top margin = >=28px >= 26px bar height). */
const IM_HOVER_META_CLEARANCE_CLS = "mb-4"
const ACTIVE_CHANNEL_PILL_CLS =
  "bg-[var(--raised)] text-foreground shadow-xs ring-1 ring-inset ring-border/75 dark:ring-border/90"

/** 对话's tabs (#706): Steve, then one per IM platform you see, named `platform · identity`, plus All channels. Links, not a selection:
 *  a tab always leads where it says. `current`: "steve", "all", or the channel account (connection) open now */
export function ChannelTabs({ channels, current }: { channels?: readonly ChannelEntry[]; current: string }) {
  if (!channels?.length) return null
  return <ChannelTabsTray channels={channels} current={current} />
}

function ChannelTabsTray({ channels, current }: { channels: readonly ChannelEntry[]; current: string }) {
  const t = useT()
  const [scrollRef, more] = useScrollMore<HTMLElement>("x")
  useEffect(() => {
    if (!current || current === "steve" || current === "all") return
    const active = channels.find((c) => c.connection === current)
    if (active) rememberIdentity(active.provider, active.connection)
  }, [channels, current])
  const platforms = platformsOf(channels)
  const fade = `${CHANNEL_SCROLL_FADE_PX}px`
  const mask =
    more === "end"
      ? `linear-gradient(to right, black calc(100% - ${fade}), transparent)`
      : more === "start"
        ? `linear-gradient(to left, black calc(100% - ${fade}), transparent)`
        : more
          ? `linear-gradient(to right, transparent, black ${fade}, black calc(100% - ${fade}), transparent)`
          : undefined
  return (
    <nav
      ref={scrollRef}
      aria-label={t("thread:conv.channels")}
      className="flex min-w-0 max-w-full items-center overflow-x-auto [scrollbar-width:none] [&::-webkit-scrollbar]:hidden"
      style={mask ? { maskImage: mask, WebkitMaskImage: mask } : undefined}
      data-channel-tabs
      data-more={more}
    >
      <div className="inline-flex shrink-0 items-center gap-0.5 rounded-lg border border-border/60 bg-muted/80 p-0.5 dark:bg-muted/50">
        <Tab href="#/" on={current === "steve"} channel="steve" className={current === "steve" ? ACTIVE_CHANNEL_PILL_CLS : undefined}>
          {st.bots.steve?.n ?? "Steve"}
        </Tab>
        {platforms.map((p) => {
          const here = p.entries.find((c) => c.connection === current)
          const shown = here ?? p.entries.find((c) => c.connection === lastIdentity(p.provider)) ?? p.entries[0]
          const otherUnread = Math.max(0, p.unread - shown.unread)
          const switchTitle = otherUnread > 0 ? t("thread:conv.otherIdentityUnread", { count: otherUnread }) : t("thread:conv.switchIdentity")
          const multi = p.entries.length > 1
          return (
            <span
              key={p.provider}
              className={cn("inline-flex shrink-0 items-center rounded-md", multi && here && ACTIVE_CHANNEL_PILL_CLS)}
              data-channel-platform={p.provider}
            >
              <Tab
                href={"#/im/" + encodeURIComponent(shown.connection)}
                on={!!here}
                channel={shown.connection}
                count={shown.unread}
                className={multi ? "rounded-r-none pr-1" : here ? ACTIVE_CHANNEL_PILL_CLS : undefined}
                title={t(shown.mode === "self" ? "thread:conv.channelSelf" : "thread:conv.channelBot", { provider: p.provider, name: shown.name })}
              >
                {p.provider} · {shown.name}
              </Tab>
              {multi && <DropdownMenu>
                <DropdownMenuTrigger
                  render={
                    <button
                      type="button"
                      title={switchTitle}
                      aria-label={switchTitle}
                      className={cn(
                        "inline-flex h-7 cursor-pointer items-center rounded-l-none rounded-r-md pl-0.5 pr-1 transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-ring",
                        here ? "text-foreground/70 hover:text-foreground" : "text-tertiary hover:text-foreground",
                      )}
                      data-channel-identity
                    />
                  }
                >
                  <ChevronDownIcon className="size-3.5" />
                  {otherUnread > 0 && <span className="ml-0.5 size-1.5 rounded-full bg-primary" aria-hidden data-channel-identity-unread-dot />}
                </DropdownMenuTrigger>
                <DropdownMenuContent align="start" className="min-w-52">
                  {p.entries.map((c) => <DropdownMenuItem key={c.connection} onClick={() => { rememberIdentity(p.provider, c.connection); go("#/im/" + encodeURIComponent(c.connection)) }} data-channel-identity-option={c.connection}>
                    {c.mode === "self" ? <UserIcon /> : <MessagesSquareIcon />}
                    <span className="min-w-0 flex-1 truncate">{c.name}</span>
                    {!!c.unread && <span className="shrink-0 type-footnote tabular-nums text-tertiary" data-channel-identity-unread={c.unread}>{c.unread}</span>}
                    <span className="shrink-0 type-footnote text-tertiary">{t(c.mode === "self" ? "thread:conv.identitySelf" : "thread:conv.identityBot")}</span>
                  </DropdownMenuItem>)}
                </DropdownMenuContent>
              </DropdownMenu>}
            </span>
          )
        })}
        <Tab href="#/im" on={current === "all"} channel="all" className={current === "all" ? ACTIVE_CHANNEL_PILL_CLS : undefined}>
          {t("thread:conv.allChannels")}
        </Tab>
      </div>
    </nav>
  )
}

function Tab({ href, on, channel, count, title, className, children }: { href: string; on: boolean; channel: string; count?: number; title?: string; className?: string; children: ReactNode }) {
  const t = useT()
  const ref = useRef<HTMLAnchorElement>(null)
  useEffect(() => {
    if (on) ref.current?.scrollIntoView({ inline: "nearest", block: "nearest" })
  }, [on])
  return (
    <a
      ref={ref}
      href={href}
      aria-current={on ? "page" : undefined}
      title={title}
      data-channel={channel}
      className={cn(
        "inline-flex h-7 shrink-0 items-center gap-1.5 whitespace-nowrap rounded-md px-2 type-footnote transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-ring",
        on ? "font-medium text-foreground" : "text-muted-foreground hover:text-foreground",
        className,
      )}
    >
      <span>{children}</span>
      {!!count && (
        <span
          className={cn("type-footnote tabular-nums", on ? "text-foreground/70" : "text-tertiary")}
          aria-label={t("thread:conv.unread", { count })}
          data-channel-unread={count}
        >
          {count}
        </span>
      )}
    </a>
  )
}

/* ───────── the page ───────── */

type ListScope = { kind: "pending" } | { kind: "all" } | { kind: "conn"; id: string }

const scopeHref = (s: ListScope) => (s.kind === "conn" ? "#/im/" + encodeURIComponent(s.id) : "#/im")

const NOOP_SELECT_TAB = () => {}
const NOOP_CLEAR_TARGET = () => {}

/** `#/im` (all chats), `#/im/<connection>` (its chats), or `#/c/<space>[?m=<id>]` (one chat, optionally anchored to a message) */
export default function ImPage({ connection, space, focusMessage }: { connection?: string; space?: string; focusMessage?: string }) {
  const t = useT()
  const { channels, error: channelsError, retry } = useChannels()
  useShellSelector(() => st.bots.steve)
  const readingOlderRef = useRef(() => false)
  const conversation = useConversation(space, focusMessage, { readingOlder: () => readingOlderRef.current() })
  const desktop = useDesktopLayout(DESKTOP_LG_BREAKPOINT_PX)
  /* remember whether `space` was opened from the visible list so opening a shared group keeps the user's chosen account */
  const openedFromList = useRef<{ space: string; fromList: boolean } | null>(null)
  const [listChange, setListChange] = useState<{ space: string; closed: boolean; seq: number } | null>(null)
  const [listScope, setListScope] = useState<ListScope>(() =>
    connection !== undefined ? (connection ? { kind: "conn", id: connection } : { kind: "all" }) : { kind: "pending" },
  )
  useEffect(() => {
    if (connection !== undefined) {
      openedFromList.current = null
      setListScope(connection ? { kind: "conn", id: connection } : { kind: "all" })
      return
    }
    if (!space) {
      setListScope({ kind: "all" })
      return
    }
    if (openedFromList.current?.space === space) return
    if (conversation.data) {
      const conn = conversation.data.badge.connection
      setListScope(conn ? { kind: "conn", id: conn } : { kind: "all" })
    } else if (conversation.data === null || conversation.error) {
      setListScope({ kind: "all" })
    } else {
      setListScope({ kind: "pending" })
    }
  }, [connection, space, conversation.data, conversation.error])
  /* an account no longer seen: back to Steve rather than an empty page */
  useEffect(() => { if (connection && channels && !channels.some((c) => c.connection === connection)) go("#/") }, [connection, channels])
  const userTz = useUserTimezone()?.effective || ""
  const todayTz = resolveTodayTz(userTz)
  const tabCurrent = listScope.kind === "conn" ? listScope.id : listScope.kind === "all" ? "all" : ""
  const listConn = listScope.kind === "conn" ? listScope.id : listScope.kind === "all" ? "" : undefined
  const backHref = scopeHref(listScope)
  const cameFromList = !!space && openedFromList.current?.space === space && openedFromList.current.fromList
  return (
    <div className="relative flex h-full min-h-0 overflow-hidden text-foreground" data-chat-page data-im-page data-chat-conversation={space?.replace(/^chan:/, "")}
      data-chat-conversation-ready={space ? !!conversation.data && !conversation.loading && !conversation.error : undefined}>
      <div className="relative flex min-h-0 min-w-0 flex-1 flex-col">
        <ChatHeaderBar
          tabs={channels?.length ? <ChannelTabs channels={channels} current={tabCurrent} /> : undefined}
          actions={<RailToggle />}
        />
        {channelsError && <div role="alert" className="flex items-center gap-2 px-4 type-footnote text-destructive sm:px-6">{channelsError}<Button size="xs" variant="ghost" onClick={retry}>{t("common:action.retry")}</Button></div>}
        <div className="flex min-h-0 min-w-0 flex-1">
          <ConversationList connection={listConn} current={space} backHref={backHref}
            hidden={!desktop && !!space}
            externalChange={listChange}
            onOpened={(openedSpace) => { openedFromList.current = { space: openedSpace, fromList: true } }}
            className={desktop ? "w-80 shrink-0 border-r border-border/60" : space ? "hidden" : "min-w-0 flex-1"} />
          {(desktop || space) && (space
            ? <ImConversation key={space} space={space} focusMessage={focusMessage} conversation={conversation} readingOlderRef={readingOlderRef} back={desktop ? undefined : backHref} cameFromList={cameFromList} closeTo={backHref}
                onClosed={(closedSpace) => setListChange((prev) => ({ space: closedSpace, closed: true, seq: (prev?.seq ?? 0) + 1 }))} />
            : <div className="flex min-w-0 flex-1 items-center justify-center" data-im-empty><Empty icon={<MessagesSquareIcon />} title={t("thread:conv.pickOne")} /></div>)}
        </div>
      </div>
      <ChatRightRail
        selectedTarget={null}
        onSelectTab={NOOP_SELECT_TAB}
        onClearTarget={NOOP_CLEAR_TARGET}
        tz={todayTz}
      />
    </div>
  )
}

/* ───────── the list of chats ───────── */

const kindLabel = (b: Pick<ConvBadge, "dm" | "member_count">) => (b.dm ? tr("thread:conv.dm") : b.member_count ? tr("thread:conv.groupMembers", { count: b.member_count }) : tr("thread:conv.group"))

/** conversations loaded per list page */
const LIST_PAGE_SIZE = 50
/** auto-refresh silently only while viewing page 1 near the top */
const LIST_AUTO_REFRESH_TOP_PX = 120

/** one account's chats: search, which ones (not closed by default), each with its last line, time and new messages.
 *  Closing a chat only folds it out of your list; the chat and its record stay */
function ConversationList({ connection, current, backHref, hidden, externalChange, onOpened, className }: {
  connection?: string; current?: string; backHref: string; hidden?: boolean; externalChange?: { space: string; closed: boolean; seq: number } | null; onOpened: (space: string) => void; className?: string
}) {
  const t = useT()
  const [query, setQuery] = useState("")
  const [state, setState] = useState<ConvState>("open")
  const [rows, setRows] = useState<ConvRow[]>([])
  const [next, setNext] = useState<number | null>(null)
  const [loading, setLoading] = useState(true)
  const [hasUpdates, setHasUpdates] = useState(false)
  const [error, setError] = useState("")
  const [busy, setBusy] = useState<string | null>(null)
  const request = useRef(0), alive = useRef(true), scroller = useRef<HTMLDivElement>(null), savedScroll = useRef(0)
  const rowsCount = useRef(0); rowsCount.current = rows.length
  useEffect(() => { alive.current = true; return () => { alive.current = false } }, [])
  useLayoutEffect(() => {
    if (!hidden && scroller.current) scroller.current.scrollTop = savedScroll.current
  }, [hidden])
  const scope = st.workspace?.id
  useEffect(() => {
    setRows([]); setNext(null); setHasUpdates(false); savedScroll.current = 0
  }, [connection, scope])
  /* a write that finishes after the list went away (another workspace, another page) does nothing more */
  const live = () => alive.current && st.workspace?.id === scope
  const load = useCallback((offset = 0) => {
    if (connection === undefined) {
      setLoading(true); setError("")
      return
    }
    const id = ++request.current
    setLoading(true); setError(""); if (!offset) setHasUpdates(false)
    conversationsApi.page(query, state, offset, connection).then((r) => {
      if (id !== request.current || st.workspace?.id !== scope) return
      setRows((old) => (offset ? [...old, ...r.conversations.filter((x) => !old.some((y) => y.space === x.space))] : r.conversations))
      setNext(r.has_more ? r.next_offset ?? offset + r.conversations.length : null)
    }).catch((e) => { if (id === request.current) setError(e?.message || tr("thread:conv.loadFailed")) })
      .finally(() => { if (id === request.current) setLoading(false) })
  }, [query, state, connection, scope])
  /* a write that finishes later refreshes the list as it is filtered then, not as it was when the write began */
  const latestLoad = useRef(load); latestLoad.current = load
  const applyClosedChange = useCallback((targetSpace: string, closed: boolean) => {
    setRows((old) => {
      if ((state === "closed" && !closed) || (state === "open" && closed)) return old.filter((x) => x.space !== targetSpace)
      return old.map((x) => (x.space === targetSpace ? { ...x, closed } : x))
    })
    if (connection !== undefined && rowsCount.current <= LIST_PAGE_SIZE) latestLoad.current(0)
  }, [state, connection])
  useEffect(() => {
    if (externalChange) applyClosedChange(externalChange.space, externalChange.closed)
  }, [externalChange, applyClosedChange])
  useEffect(() => {
    if (connection === undefined) return
    if (!query) { load(); return () => { request.current++ } }
    const timer = setTimeout(() => load(), 180)
    return () => { clearTimeout(timer); request.current++ }
  }, [load, query, connection])
  useEffect(() => {
    const onRead = (e: Event) => {
      const readSpace = (e as CustomEvent<{ space?: string }>).detail?.space
      if (readSpace) setRows((old) => old.map((r) => (r.space === readSpace && r.unread ? { ...r, unread: 0 } : r)))
    }
    window.addEventListener(READ_EV, onRead)
    return () => window.removeEventListener(READ_EV, onRead)
  }, [])
  /* a new message moves its chat to the top when on page 1 near the top; paged or scrolled lists offer a quiet refresh */
  useHubEvents(["chan_message", "space"], () => {
    if (connection === undefined) return
    const nearTop = (scroller.current?.scrollTop ?? 0) <= LIST_AUTO_REFRESH_TOP_PX
    if (rowsCount.current <= LIST_PAGE_SIZE && nearTop) load(0)
    else setHasUpdates(true)
  }, 800, { maxWait: 4000 })
  const setClosed = async (space: string, closed: boolean) => {
    const hash = location.hash
    setBusy(space); setError("")
    try {
      await conversationsApi.preference(space, closed)
      if (!live()) return
      if (closed && current === space && location.hash === hash) go(backHref)
      latestLoad.current()
    } catch (e) { if (live()) setError(e instanceof Error ? e.message : tr("thread:conv.saveFailed")) }
    finally { if (live()) setBusy(null) }
  }
  const open = async (r: ConvRow) => {
    const hash = location.hash
    if (r.closed) {
      setBusy(r.space); setError("")
      try {
        await conversationsApi.preference(r.space, false)
        if (live()) applyClosedChange(r.space, false)
      } catch (e) { if (live()) setError(e instanceof Error ? e.message : tr("thread:conv.restoreFailed")); return } finally { if (live()) setBusy(null) }
    }
    if (live() && location.hash === hash) {
      onOpened(r.space)
      go("#/c/" + r.space)
    }
  }
  return (
    <aside className={cn("flex min-h-0 flex-col", className)} aria-label={t("thread:conv.list")} data-conversation-list>
      <div className="flex shrink-0 items-center gap-1 px-3 pb-2 pt-3">
        <SearchField size="sm" className="min-w-0 flex-1" aria-label={t("thread:conv.search")} placeholder={t("thread:conv.searchPlaceholder")} value={query} onChange={(e) => setQuery(e.target.value)} />
        <Select quiet testId="conv-state" label={t("thread:conv.stateLabel")} value={state} onChange={(v) => setState(v as ConvState)}
          options={(["open", "closed", "all", "replied"] as const).map((k) => ({ v: k, l: t(`thread:conv.state.${k}`) }))} />
      </div>
      {hasUpdates && <div className="px-3 pb-2"><Button size="xs" variant="secondary" className="w-full" onClick={() => load(0)} data-conv-refresh>{t("thread:conv.updated")}</Button></div>}
      {error && <div role="alert" className="flex items-center gap-2 px-4 pb-2 type-footnote text-destructive">{error}<Button size="xs" variant="ghost" onClick={() => load()}>{t("common:action.retry")}</Button></div>}
      <div ref={scroller} onScroll={(e) => { savedScroll.current = e.currentTarget.scrollTop }} className="min-h-0 flex-1 overflow-y-auto overscroll-contain px-2 pb-6" aria-busy={loading}>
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
  const steveName = useShellSelector(() => st.bots.steve?.n ?? "Steve")
  const preview = r.closed ? null : conversationPreview(r, steveName)
  return (
    <div className={cn("group/row flex min-w-0 items-center rounded-lg pr-1.5 transition-colors", on ? "bg-accent" : "hover:bg-accent/60")} data-conversation-row={r.space} aria-current={on ? "true" : undefined}>
      <button type="button" disabled={busy} onClick={onOpen} className="flex min-w-0 flex-1 cursor-pointer items-center gap-3 py-2.5 pl-2.5 pr-1 text-left disabled:opacity-60"
        aria-label={r.closed ? t("thread:conv.restoreOpen", { name: r.name }) : t("thread:conv.openNamed", { name: r.name })}>
        <ConversationAvatar b={r} size={36} />
        <span className="flex min-w-0 flex-1 flex-col">
          <span className="flex min-w-0 items-baseline gap-2">
            <span className={cn("min-w-0 flex-1 truncate type-callout", r.unread ? "font-semibold text-foreground" : "font-medium text-foreground/90")}>{r.name}</span>
            {r.last > 0 && <time className="shrink-0 type-footnote tabular-nums text-tertiary" dateTime={new Date(r.last).toISOString()} data-conversation-last>{tm(r.last)}</time>}
          </span>
          <span className="flex min-w-0 items-center gap-2">
            <span className="min-w-0 flex-1 truncate type-footnote text-muted-foreground" data-conversation-author={r.closed ? undefined : r.last_author}>
              {preview
                ? <>{preview.sender && <span className="text-foreground/75">{t("thread:conv.senderPrefix", { sender: preview.sender })}</span>}{preview.text}</>
                : t("thread:conv.rowMetaClosed", { provider: r.provider, kind: kindLabel(r) })}
            </span>
            {!!r.unread && <Badge tone="info" count={r.unread} aria-label={t("thread:conv.unread", { count: r.unread })} data-conversation-unread={r.unread} />}
          </span>
        </span>
      </button>
      <DropdownMenu>
        <DropdownMenuTrigger render={<Button variant="ghost" size="icon-xs" className="shrink-0 text-muted-foreground transition-opacity [@media(hover:hover)]:opacity-0 [@media(hover:hover)]:group-hover/row:opacity-100 focus-visible:opacity-100 data-[popup-open]:opacity-100" aria-label={t("common:action.more")} data-conversation-menu={r.space} />}>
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

function ImConversation({ space, focusMessage, conversation, readingOlderRef, back, cameFromList, closeTo, onClosed }: {
  space: string; focusMessage?: string; conversation: ReturnType<typeof useConversation>; readingOlderRef: { current: () => boolean }; back?: string; cameFromList?: boolean; closeTo: string; onClosed?: (space: string) => void
}) {
  const t = useT()
  const { data, error, loading, reload, older, loadingOlder, olderError, emptyAutoAttempts, loadNewer, jumpToLatest, loadingNewer } = conversation
  const focus = focusMessage?.trim() || undefined
  const focusKey = focus ? `${space}\0${focus}` : null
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
  const visibleRecords = useMemo(() => {
    if (!data) return []
    if (!ownedDrafts.decisions.size) return data.records
    return data.records.filter((r) => !isOwnedDraftRecord(r, ownedDrafts))
  }, [data, ownedDrafts])
  const items = useMemo(() => imTimeline(visibleRecords, me), [visibleRecords, me])
  const shownOut = useMemo(() => {
    const ids = new Set<string>(), decisions = new Set<string>()
    for (const r of visibleRecords) {
      if (r.direction === "out" && r.out && r.out.status !== "sent") {
        ids.add(r.id)
        if (r.out.decision) decisions.add(r.out.decision)
      }
    }
    return { ids, decisions }
  }, [visibleRecords])
  const memory = useMemo<ProcessMemory>(() => new Map(), [space])
  const hasSpaceLive = useSpaceLive(space, (s) => s.thinking || !!s.live || !!s.draft)
  const [stoppingTurn, setStoppingTurn] = useState(false)
  const badge = data?.badge, provider = badge?.open_provider ?? badge?.provider
  const scroller = useRef<HTMLDivElement>(null), stuck = useRef(!focusKey), fromEnd = useRef(0)
  readingOlderRef.current = () => !stuck.current
  const prependAnchor = useRef<{ oldestId: string | null; oldestTop: number | null; scrollHeight: number; scrollTop: number } | null>(null)
  const programmaticTop = useRef<number | null>(null)
  const scrolledFocus = useRef<string | null>(null)
  const [unresolvedFallback, setUnresolvedFallback] = useState<{ focus: string; reason: RecordAroundFallback } | null>(null)
  const lastTop = useRef(0), lastHeight = useRef(0)
  const setProgrammaticScrollTop = useCallback((el: HTMLDivElement, target: number) => {
    const prev = el.scrollTop
    const max = Math.max(0, el.scrollHeight - el.clientHeight)
    el.scrollTop = Math.max(0, Math.min(target, max))
    const applied = el.scrollTop
    if (Math.abs(applied - prev) > 0.5) {
      programmaticTop.current = applied
    }
    lastTop.current = applied
    lastHeight.current = el.scrollHeight
    fromEnd.current = el.scrollHeight - applied
  }, [])
  const relativeTopOf = (el: HTMLDivElement, id: string | null): number | null => {
    if (!id) return null
    const node = el.querySelector(`[data-msg="${CSS.escape(id)}"]`) as HTMLElement | null
    return node ? node.getBoundingClientRect().top - el.getBoundingClientRect().top : null
  }
  const pinBottom = useCallback((el: HTMLDivElement) => {
    setProgrammaticScrollTop(el, Math.max(0, el.scrollHeight - el.clientHeight))
  }, [setProgrammaticScrollTop])
  const shouldStayPinned = useCallback((el: HTMLDivElement): boolean => {
    if (shouldStayPinnedBottom({
      stuck: stuck.current,
      scrollTop: el.scrollTop,
      lastTop: lastTop.current,
      scrollHeight: el.scrollHeight,
      clientHeight: el.clientHeight,
      stickPx: STICK_PX,
    })) {
      return true
    }
    // Preserve `lastTop.current` here so the deferred async `scroll` event still sees
    // `top < prevTop - 1` (`scrolledUp = true`) and triggers `shouldAutoLoadOlder`.
    stuck.current = false
    return false
  }, [])
  const hold = useCallback(() => {
    stuck.current = false
    const el = scroller.current
    if (el) {
      lastTop.current = el.scrollTop
      lastHeight.current = el.scrollHeight
      fromEnd.current = el.scrollHeight - el.scrollTop
    }
  }, [])
  /* the newest at the bottom; anchored jumps center the target message without fighting auto-pin; earlier pages keep place */
  useLayoutEffect(() => {
    const el = scroller.current
    if (!el) return
    if (focusKey && scrolledFocus.current !== focusKey) {
      if (data && data.anchoredTo === focus) {
        if (data.aroundFallback) {
          scrolledFocus.current = focusKey
          stuck.current = true
          setUnresolvedFallback(null)
          pinBottom(el)
          return
        }
        const target = el.querySelector(`[data-msg="${CSS.escape(focus!)}"]`) as HTMLElement | null
        if (target) {
          stuck.current = false
          const elRect = el.getBoundingClientRect()
          const targetRect = target.getBoundingClientRect()
          const targetTopInScroller = targetRect.top - elRect.top + el.scrollTop
          const centered = targetTopInScroller - Math.max(0, (el.clientHeight - targetRect.height) / 2)
          setProgrammaticScrollTop(el, centered)
          scrolledFocus.current = focusKey
          setUnresolvedFallback(null)
          return
        }
        // Target row is absent from the rendered timeline (e.g. a purged record folded into a
        // retention run, or an open draft rendered by <ConversationDraft> at the bottom): always
        // settle `scrolledFocus` so earlier-page anchoring and auto-pin never stall.
        scrolledFocus.current = focusKey
        stuck.current = true
        if (isOwnedDraftAnchor(focus!, data.records, ownedDrafts)) {
          setUnresolvedFallback(null)
        } else {
          const purged = data.records.some((r) => r.id === focus && (!!r.purged || (r.text === null && !r.attachments?.length)))
          setUnresolvedFallback({ focus: focus!, reason: purged ? "purged" : "missing" })
        }
        pinBottom(el)
      }
      return
    }
    const anchor = prependAnchor.current
    if (anchor) {
      const curOldest = visibleRecords[0]?.id ?? null
      const stillHasAnchor = anchor.oldestId !== null && visibleRecords.some((r) => r.id === anchor.oldestId)
      const prepended = stillHasAnchor && curOldest !== null && curOldest !== anchor.oldestId
      if (prepended) {
        const curRel = anchor.oldestTop !== null ? relativeTopOf(el, anchor.oldestId) : null
        if (curRel !== null && anchor.oldestTop !== null) {
          setProgrammaticScrollTop(el, el.scrollTop + (curRel - anchor.oldestTop))
        } else {
          const delta = Math.max(0, el.scrollHeight - anchor.scrollHeight)
          setProgrammaticScrollTop(el, anchor.scrollTop + delta)
        }
        prependAnchor.current = null
      } else if (!stillHasAnchor && anchor.oldestId !== null) {
        prependAnchor.current = null
        if (shouldStayPinned(el)) pinBottom(el)
      } else if (!loadingOlder) {
        prependAnchor.current = null
      } else {
        anchor.scrollHeight = el.scrollHeight
        anchor.oldestTop = relativeTopOf(el, anchor.oldestId)
      }
    } else if (shouldStayPinned(el)) pinBottom(el)
  }, [items, ownedDrafts, hasSpaceLive, pinBottom, shouldStayPinned, setProgrammaticScrollTop, focusKey, focus, data, visibleRecords, loadingOlder])
  useEffect(() => {
    scrolledFocus.current = null
    setUnresolvedFallback(null)
    const el = scroller.current, inner = el?.firstElementChild
    stuck.current = !focusKey
    prependAnchor.current = null
    programmaticTop.current = null
    lastTop.current = el?.scrollTop ?? 0
    lastHeight.current = el?.scrollHeight ?? 0
    if (!el || !inner) return
    const syncBottom = () => {
      if (!prependAnchor.current && el.scrollHeight !== lastHeight.current && shouldStayPinned(el)) pinBottom(el)
      else if (!stuck.current) lastHeight.current = el.scrollHeight
    }
    const ro = new ResizeObserver(() => {
      if (!prependAnchor.current && shouldStayPinned(el)) pinBottom(el)
      else lastHeight.current = el.scrollHeight
    })
    const mo = new MutationObserver(syncBottom)
    ro.observe(inner); ro.observe(el)
    mo.observe(inner, { childList: true, subtree: true, characterData: true })
    return () => { ro.disconnect(); mo.disconnect() }
  }, [space, focusKey, pinBottom, shouldStayPinned])
  const triggerOlder = useCallback((manual: boolean) => {
    const el = scroller.current
    if (!el || loadingOlder) return
    if (!prependAnchor.current) {
      const oldestId = visibleRecords[0]?.id ?? null
      prependAnchor.current = {
        oldestId,
        oldestTop: relativeTopOf(el, oldestId),
        scrollHeight: el.scrollHeight,
        scrollTop: el.scrollTop,
      }
    }
    stuck.current = false
    older({ manual })
  }, [loadingOlder, visibleRecords, older])
  const onScroll = () => {
    const el = scroller.current
    if (!el) return
    const top = el.scrollTop
    const prevTop = lastTop.current
    const wasProgrammatic =
      programmaticTop.current !== null && Math.abs(top - programmaticTop.current) <= 1.5
    if (programmaticTop.current !== null) programmaticTop.current = null
    if (wasProgrammatic) {
      lastTop.current = top
      lastHeight.current = el.scrollHeight
      fromEnd.current = el.scrollHeight - top
      return
    }
    const scrolledUp = top < prevTop - 1
    const dist = el.scrollHeight - top - el.clientHeight
    if (dist < STICK_PX) {
      stuck.current = true
      lastTop.current = top
      lastHeight.current = el.scrollHeight
    } else if (top < lastTop.current - 1 || el.scrollHeight === lastHeight.current) {
      stuck.current = false
      lastTop.current = top
      lastHeight.current = el.scrollHeight
    }
    fromEnd.current = el.scrollHeight - top
    if (prependAnchor.current) {
      prependAnchor.current.scrollTop = top
      prependAnchor.current.oldestTop = relativeTopOf(el, prependAnchor.current.oldestId)
    }
    const focusSettled = !focusKey || scrolledFocus.current === focusKey
    if (focusSettled && data && shouldAutoLoadOlder({
      scrollTop: top,
      scrollHeight: el.scrollHeight,
      clientHeight: el.clientHeight,
      stuckAtBottom: stuck.current,
      scrolledUp,
      hasNext: !!data.next,
      hasRemote: data.remoteMore,
      loadingOlder,
      olderError,
      emptyAutoAttempts,
    })) {
      triggerOlder(false)
    }
  }
  const earlier = () => { triggerOlder(true) }
  /* closing folds the chat out of your list (the chat and its record stay); its account's list is where you land */
  const [closing, setClosing] = useState(false), [closeError, setCloseError] = useState("")
  const [stoppingIds, setStoppingIds] = useState<ReadonlySet<string>>(() => new Set())
  const [cancellingIds, setCancellingIds] = useState<ReadonlySet<string>>(() => new Set())
  const [stopError, setStopError] = useState("")
  const alive = useRef(true)
  useEffect(() => { alive.current = true; return () => { alive.current = false } }, [])
  useEffect(() => {
    setCancellingIds((prev) => {
      if (!prev.size) return prev
      const active = new Set(visibleRecords.filter((r) => canStopHandling(r.handling)).map((r) => r.id))
      let changed = false
      const next = new Set<string>()
      for (const id of prev) {
        if (active.has(id)) next.add(id)
        else changed = true
      }
      return changed ? next : prev
    })
  }, [visibleRecords])
  const stopTurn = useCallback(async (r: ConvRecord) => {
    setStopError("")
    setStoppingIds((prev) => new Set(prev).add(r.id))
    try {
      const res = await conversationsApi.stop(space, {
        ...(r.turn ? { turn: r.turn } : {}),
        message_id: r.id,
      })
      if (!alive.current) return
      if (res.outcome === "cancelling_active") {
        setCancellingIds((prev) => new Set(prev).add(r.id))
      }
      reload()
    } catch (e) {
      if (alive.current) setStopError(e instanceof Error ? e.message : tr("thread:record.stopFailed"))
    } finally {
      if (alive.current) {
        setStoppingIds((prev) => {
          if (!prev.has(r.id)) return prev
          const next = new Set(prev)
          next.delete(r.id)
          return next
        })
      }
    }
  }, [space, reload])
  const stopLiveTurn = useCallback(async () => {
    setStopError("")
    setStoppingTurn(true)
    try {
      await conversationsApi.stop(space)
      if (alive.current) reload()
    } catch (e) {
      if (alive.current) setStopError(e instanceof Error ? e.message : tr("thread:record.stopFailed"))
    } finally {
      if (alive.current) setStoppingTurn(false)
    }
  }, [space, reload])
  const close = async () => {
    const hash = location.hash
    setClosing(true); setCloseError("")
    try {
      await conversationsApi.preference(space, true)
      onClosed?.(space)
      if (location.hash === hash) go(closeTo)
    } catch (e) { setCloseError(e instanceof Error ? e.message : tr("thread:conv.saveFailed")) }
    finally { setClosing(false) }
  }
  const focusFallback = activeFocusFallback(focus, data?.anchoredTo, data?.aroundFallback, unresolvedFallback)
  return (
    <section className="flex min-w-0 flex-1 flex-col" aria-label={badge?.name} data-im-conversation={space}>
      <div className="flex h-12 shrink-0 items-center gap-2 border-b border-border/60 px-3 sm:px-5" data-im-head>
        {back && <Button variant="ghost" size="icon-sm" className="-ml-1 text-muted-foreground" aria-label={t("thread:conv.backToList")} onClick={() => (cameFromList ? history.back() : go(back))} data-im-back><ArrowLeftIcon /></Button>}
        {badge && <ConversationAvatar b={badge} size={28} head />}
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
      {focusFallback && <div role="status" className="shrink-0 border-b border-border/60 bg-muted/40 px-4 py-2 text-center type-footnote text-muted-foreground sm:px-6" data-im-focus-missing={focusFallback}>
        {t(focusFallback === "purged" ? "thread:record.locatedPurged" : "thread:record.locatedMissing")}
      </div>}
      {closeError && <p role="alert" className="px-4 pt-2 type-footnote text-destructive sm:px-6">{closeError}</p>}
      {stopError && <p role="alert" className="px-4 pt-2 type-footnote text-destructive sm:px-6" data-stop-error>{stopError}</p>}
      <div ref={scroller} onScroll={onScroll} className="min-h-0 flex-1 overflow-y-auto overflow-x-hidden overscroll-contain" data-chat-scroll>
        <div className={cn("mx-auto flex w-full flex-col px-4 pb-10 pt-4 sm:px-6", CHAT_COLUMN_MAX_W)} data-im-timeline
          onClickCapture={(e) => {
            const toggle = (e.target as Element | null)?.closest?.("[data-steps-toggle]")
            if (toggle && toggle.getAttribute("aria-expanded") !== "true") hold()
          }}>
          {data && (
            <OlderRecords
              more={!!data.next || data.remoteMore}
              remote={!data.next && data.remoteMore}
              loading={loadingOlder}
              historyEnd={data.historyEnd}
              error={olderError}
              hasRecords={visibleRecords.length > 0}
              onMore={earlier}
            />
          )}
          {loading && !data && <p role="status" className="flex items-center justify-center gap-2 py-6 type-callout text-muted-foreground" data-conv-loading><Spinner className="size-3.5" />{t("common:state.loading")}</p>}
          {error && <div role="alert" className="flex flex-wrap items-center justify-center gap-2 py-3 type-callout text-destructive" data-conv-error><span>{t("pages:chat.loadFailed")}</span><Button size="sm" variant="outline" onClick={reload} data-conv-retry>{t("common:action.retry")}</Button></div>}
          {!loading && !error && data === null && <div className="py-16 text-center type-body text-muted-foreground" data-conv-missing>{t("pages:chat.missing")}</div>}
          {items.map((x, n) => {
            const h = x.k === "msg" ? x.r.handling : undefined
            const hideHandling = !!h && (
              (h.state === "drafted" && ((!!h.decision && (ownedDrafts.decisions.has(h.decision) || shownOut.decisions.has(h.decision))) || (!!h.out_message_id && shownOut.ids.has(h.out_message_id)))) ||
              ((h.state === "failed" || h.state === "blocked" || h.state === "unknown") && ((!!h.decision && shownOut.decisions.has(h.decision)) || (!!h.out_message_id && shownOut.ids.has(h.out_message_id))))
            )
            const next = items[n + 1]
            const runEnd = x.k === "msg" && !(next?.k === "msg" && !next.head)
            const stoppable = x.k === "msg" && canStopHandling(h)
            const stopping = x.k === "msg" && (stoppingIds.has(x.r.id) || cancellingIds.has(x.r.id))
            const focused = x.k === "msg" && !!focus && x.r.id === focus
            return <ImRow key={x.k === "msg" || x.k === "system" ? x.r.id : `${x.k}:${n}`} item={x} provider={provider} spaceId={badge?.space_id ?? space.replace(/^chan:/, "")} connectionId={badge?.connection ?? null} answer={x.k === "msg" ? answers.get(x.r.id) : undefined} memory={memory} last={n === items.length - 1} runEnd={runEnd} focused={focused} hideHandling={hideHandling} onExpand={hold} onReload={reload} onStop={stoppable ? stopTurn : undefined} stopping={stopping} />
          })}
          {data && <NewerRecords more={!!data.newer} loading={loadingNewer} onMore={loadNewer} onJumpLatest={() => {
            prependAnchor.current = null
            stuck.current = true
            const el = scroller.current
            if (el) {
              lastTop.current = el.scrollTop
              lastHeight.current = el.scrollHeight
            }
            if (focus) go("#/c/" + encodeURIComponent(space))
            else jumpToLatest()
          }} />}
          {data && !data.newer && <SpaceLiveSteps space={space} memory={memory} onStop={() => void stopLiveTurn()} stopping={stoppingTurn} />}
          {data && !data.newer && <div className="mt-6 empty:hidden"><ConversationDraft conv={space} decisionIds={decisionIds} provider={provider} /></div>}
        </div>
      </div>
      {badge && <div className={cn("mx-auto w-full shrink-0 px-4 pb-[76px] pt-2 sm:px-6 md:pb-4", CHAT_COLUMN_MAX_W)} data-chat-input><ImReadOnly b={badge} /></div>}
    </section>
  )
}

const ImRow = memo(function ImRow({ item, provider, spaceId, connectionId, answer, memory, last, runEnd = true, focused = false, hideHandling, onExpand, onReload, onStop, stopping }: {
  item: ImItem; provider?: string | null; spaceId?: string; connectionId?: string | null; answer?: Msg; memory: ProcessMemory; last: boolean; runEnd?: boolean; focused?: boolean; hideHandling?: boolean; onExpand?: () => void; onReload?: () => void; onStop?: (r: ConvRecord) => void; stopping?: boolean
}) {
  const t = useT()
  if (item.k === "day") return <div className="my-5 flex items-center gap-4 type-label text-tertiary" data-chat-day><span className="h-px flex-1 bg-border/70" /><span>{dayLabel(item.at)}</span><span className="h-px flex-1 bg-border/70" /></div>
  if (item.k === "purged") return <p className="my-3 text-center type-footnote text-tertiary" title={`${clock(item.first)}–${clock(item.last)}`} data-im-purged={item.count}>{t("thread:conv.purged", { count: item.count })}</p>
  if (item.k === "system") {
    const { r } = item
    return (
      <div className="my-3 flex flex-col items-center gap-0.5 px-4 text-center" data-msg={r.id} data-im-system-notice>
        <div className="inline-flex max-w-full flex-wrap items-center justify-center gap-1.5 rounded-full bg-muted/45 px-3 py-1 type-footnote text-muted-foreground">
          <ChannelMessageBody message={r} provider={r.open_provider ?? provider} />
          <time className="shrink-0 tabular-nums text-tertiary" dateTime={new Date(r.created).toISOString()}>{clock(r.created)}</time>
        </div>
      </div>
    )
  }
  const { r, author, head, asYou } = item
  const mine = author === "me"
  const isSteve = author === "steve"
  const name = r.sender.name || t("thread:who.someone")
  const authorLabel = mine ? t("thread:who.me") : isSteve ? (st.bots.steve?.n ?? "Steve") : name
  const href = openable(r.open_url)
  const cardFrame = isStandaloneCardMessage(r)
  const showMeta = isSteve ? (focused || !!r.history) : mine ? (focused || !!r.history) : (head || focused)
  const hasHoverBar = (isSteve || mine) && (!!href || !showMeta)
  const timeEl = (
    <time className="tabular-nums text-tertiary" dateTime={new Date(r.created).toISOString()} data-msg-time>
      {clock(r.created)}
    </time>
  )
  const hoverMetaContent = hasHoverBar && (
    <>
      {!showMeta && <span className="type-footnote">{timeEl}</span>}
      {href && (
        <Button
          variant="ghost"
          size="icon-xs"
          title={openInSourceAppLabel(r.open_provider ?? provider, href)}
          aria-label={openInSourceAppLabel(r.open_provider ?? provider, href)}
          className="text-tertiary"
          onClick={() => openInApp(href)}
          data-open-in-app
        >
          <ExternalLinkIcon />
        </Button>
      )}
    </>
  )
  const hoverRevealCls =
    "pointer-events-none flex items-center gap-1 opacity-0 transition-opacity [&_button]:pointer-events-auto focus-within:opacity-100 group-hover/im:opacity-100 group-focus-within/im:opacity-100"
  const bubbleEl = (
    <div className={cn(
      "min-w-0 max-w-full",
      cardFrame
        ? "w-full max-w-[520px]"
        : isSteve
          ? "w-full type-chat text-foreground"
          : mine
            ? "rounded-2xl rounded-br-md bg-secondary px-3.5 py-2 type-chat text-foreground"
            : cn("rounded-2xl rounded-tl-md bg-card px-3.5 py-2 shadow-[var(--lift)]", !head && "rounded-tl-2xl"),
    )}
      title={showMeta ? undefined : clock(r.created)} data-im-bubble data-im-card-frame={cardFrame ? "" : undefined}>
      <LongFold onExpand={onExpand}><ChannelMessageBody message={r} provider={r.open_provider ?? provider} /></LongFold>
    </div>
  )
  return (
    <div
      tabIndex={-1}
      role="article"
      aria-label={t("pages:chat.msgBy", { author: authorLabel })}
      className={cn(
        "group/im relative flex min-w-0 flex-col gap-1 outline-none",
        head ? "mt-4" : "mt-1",
        hasHoverBar && runEnd && IM_HOVER_META_CLEARANCE_CLS,
        focused && "-mx-2.5 rounded-2xl bg-blue/[0.06] px-2.5 py-2 ring-1 ring-blue/35 transition-colors dark:bg-blue/[0.12] dark:ring-blue/45",
      )}
      data-msg={r.id} data-record={r.direction} data-im-side={mine ? "me" : "them"} data-im-steve={isSteve ? "" : undefined} data-im-focused={focused ? "true" : undefined}>
      <div className={cn("flex min-w-0", mine ? "flex-row-reverse gap-2" : isSteve ? "flex-row gap-2" : "flex-row gap-2.5")}>
        {!mine && !isSteve && <div className="w-8 shrink-0">{head && <ActorAvatar actor={partyActor({ id: r.sender.party_id, name, avatar: sameOriginPartyAvatar(r.sender.avatar) })} size={32} />}</div>}
        <div className={cn(
          "flex min-w-0 flex-col gap-1",
          isSteve ? (cardFrame ? "w-full max-w-[520px] items-start" : "flex-1 items-start") : cardFrame ? "w-full max-w-[min(520px,82%)]" : mine ? "max-w-[80%]" : "max-w-[min(640px,82%)]",
          mine ? "items-end" : "items-start",
        )}>
          {showMeta && (
            <div
              className={cn("flex flex-wrap items-baseline gap-2 type-footnote", !isSteve && "px-1", mine && "flex-row-reverse")}
              {...(isSteve ? { "data-im-meta": "" } : { "data-im-sender": "" })}
            >
              {head && !mine && !isSteve && <span className="font-medium text-foreground/80">{name}</span>}
              {timeEl}
              {r.history && <span className="text-tertiary">{t("thread:record.history")}</span>}
              {focused && <span className="inline-flex items-center rounded-full bg-blue/15 px-1.5 py-0.5 text-[11px] font-medium text-blue" data-im-focus-badge>{t("thread:record.locatedMessage")}</span>}
            </div>
          )}
          {hasHoverBar && !runEnd && mine ? (
            <div className="relative max-w-full min-w-0">
              <div
                className={cn(hoverRevealCls, "absolute right-full top-1/2 mr-1.5 -translate-y-1/2 whitespace-nowrap")}
                data-im-hover-meta
              >
                {hoverMetaContent}
              </div>
              {bubbleEl}
            </div>
          ) : bubbleEl}
        </div>
        {!isSteve && !mine && href && (
          <div className={cn(
            "flex shrink-0 items-center gap-1 opacity-0 transition-opacity focus-within:opacity-100 group-hover/im:opacity-100 group-focus-within/im:opacity-100",
            last && "[@media(hover:none)]:opacity-100",
            cn(head ? "mt-6" : "mt-1", "self-start"),
          )}>
            <Button variant="ghost" size="icon-xs" title={openInSourceAppLabel(r.open_provider ?? provider, href)} aria-label={openInSourceAppLabel(r.open_provider ?? provider, href)}
              className="text-tertiary"
              onClick={() => openInApp(href)} data-open-in-app><ExternalLinkIcon /></Button>
          </div>
        )}
      </div>
      {(asYou || (!hideHandling && handlingWorthSaying(r.handling?.state, mine, r.handling?.skip)) || r.out || answer) && (
        <div className={cn("flex w-full min-w-0 flex-col gap-1", isSteve ? "items-start self-start" : mine ? "max-w-[640px] items-end self-end" : "max-w-[682px] items-start self-start pl-[42px]")}>
          {asYou && <span className="px-1 type-footnote text-tertiary" data-im-as-you>{t("thread:conv.asYou", { name: st.bots.steve?.n ?? "Steve" })}</span>}
          {!hideHandling && handlingWorthSaying(r.handling?.state, mine, r.handling?.skip) && <HandlingLine h={r.handling} side={mine ? "end" : "start"} spaceId={spaceId} connectionId={connectionId} onReload={onReload} onStop={onStop ? () => onStop(r) : undefined} stopping={stopping} />}
          {r.out && <ImOutStatus out={r.out} side={mine ? "end" : "start"} />}
          {answer && <div className={cn("w-full min-w-0 pt-0.5", !isSteve && "max-w-[640px]")} data-im-process><StepsBlock m={answer} memory={memory} /></div>}
        </div>
      )}
      {hasHoverBar && (runEnd || isSteve) && (
        <div
          className={cn(
            hoverRevealCls,
            "absolute right-0",
            runEnd
              ? cn("top-full pt-0.5", focused && "right-2.5", last && "[@media(hover:none)]:opacity-100")
              : cn("top-0 z-10 rounded-md bg-background/90 px-1.5 backdrop-blur-xs", focused && "top-2 right-2.5"),
          )}
          data-im-hover-meta
        >
          {hoverMetaContent}
        </div>
      )}
    </div>
  )
})

/** Outbound delivery state under a channel message; open decisions stay one click away, and drafts can also be discarded here. */
function ImOutStatus({ out, side }: { out: NonNullable<ConvRecord["out"]>; side: "start" | "end" }) {
  const t = useT()
  const [closed, setClosed] = useState(false)
  const decision = out.decision ?? undefined
  const busy = useShellSelector(() => !!decision && st.pendingActions.has("decision:" + decision))
  /* a new state from the Hub replaces what a local click assumed */
  useEffect(() => setClosed(false), [out.status, decision])
  /* only a draft can be assumed closed: whatever the Hub says past it wins over a late click */
  const shown = closed && out.status === "draft" ? "discarded" : out.status
  const now = useUndoCountdown(shown === "pending", out.send_at)
  if (shown === "sent") return null
  const label = shown === "pending" ? pendingStatusLabel(out.send_at, now) : outStatusLabel(shown)
  const note = (
    <span className={cn("type-footnote", shown === "failed" || shown === "disconnected" ? "text-destructive" : "text-tertiary")} data-chan-out={shown} data-chan-out-send-at={shown === "pending" && out.send_at != null ? String(out.send_at) : undefined}>
      {outStatusText(label, out.error)}
    </span>
  )
  const activeDecision = closed && out.status === "draft" ? undefined : decision
  if (!activeDecision) return <div className="px-1">{note}</div>
  const discard = async () => { if (await discardOut(activeDecision)) setClosed(true) }
  return (
    <div className={cn("flex flex-wrap items-center gap-2 px-1", side === "end" && "justify-end")} data-chan-out-decision={activeDecision}>
      {note}
      {shown === "draft" && <Button size="xs" variant="ghost" className="text-muted-foreground" disabled={busy} onClick={() => void discard()} data-chan-out-discard>{t("thread:chanOut.discard")}</Button>}
      <Button size="xs" variant="outline" disabled={busy} onClick={() => go("#/inbox")} data-chan-out-review>{t("thread:record.open")}</Button>
    </div>
  )
}

/** a message taller than this folds to it (an alert dump, a long log), with the way to the rest */
const LONG_FOLD_PX = 320

function LongFold({ children, onExpand }: { children: ReactNode; onExpand?: () => void }) {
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
    {long && <button type="button" className="mt-1 type-footnote text-muted-foreground hover:text-foreground" aria-expanded={open} onClick={() => { if (!open) onExpand?.(); setOpen(!open) }} data-im-fold>
      {open ? t("thread:conv.foldLess") : t("thread:conv.foldMore")}
    </button>}
  </>
}
