import { messageViews, openDecisions, sessionViews, useItemView, useViewKinds } from "@/data/sync"
import { VirtualList } from "@/components/virtual-list"
import type { Virtualizer } from "@tanstack/react-virtual"
import { observeChatLive, presentedChatLive, useChatLive } from "@/data/live"
import { getItem, getItems, isWorkspaceOwner } from "@/store"
import type { RFile } from "@/api"
import { attentionApi } from "@/api/attention"
import { digestBotApi } from "@/api/digest"
import type { ItemRelationKind, ThreadRef } from "@/gen"
import { Badge } from "@/components/affect/badge-clean"
import { Files } from "@/attach"
import { MineButton } from "@/mine"
import { cue, onCue, type HeroCue } from "@/bus"
import { LiveSteps, NoticeLine, clearNoticesRequest, openRail, RailToggle, showNotices, StepsBlock, TurnInterruption, useWide, type ProcessMemory } from "@/chat2"
import { resolveTodayTz, type Agenda } from "@/calendar/model"
import { ChatRightRail } from "@/thread/chat-right-rail"
import {
  buildTodayChecklistModel,
  isChatTargetExpired,
  readStoredChatTargetEntry,
  reconcileSelectedChatTarget,
  targetFromItemId,
  targetFromTodoRow,
  writeStoredChatTarget,
  type ChatRightTab,
  type SelectedChatTarget,
} from "@/thread/chat-right-model"
import { CalendarRangeReader, WorkspaceTodosReader } from "@/thread/attention-parts"
import { ChatTodosPane, MobileAttentionStack, safeSessionStorage, type ChatTodosSummary } from "@/thread/chat-todos"
import { isMemDecision, type ChatTodoRow } from "@/thread/chat-todos-model"
import { A2uiHost } from "@/a2ui/host"
import { A2uiActionNote } from "@/a2ui/note"
import { Markdown, preloadMarkdown } from "@/components/markdown"
import { Button } from "@/components/ui/button"
import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuTrigger } from "@/components/ui/dropdown-menu"
import { Input } from "@/components/ui/input"
import { Popover, PopoverContent, PopoverTrigger } from "@/components/ui/popover"
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip"
import { draftKey } from "@/composer-draft"
import type { AttentionSinceResponse, DigestState } from "@/gen"
import { recordAttentionRows, recordFirstActionMs } from "@/perf"
import { ProposalCard } from "@/config-ui"
import { Cites, linkCites } from "@/knowledge/parts"
import { ActorAvatar } from "@/components/actor-avatar"
import { SteveModelControl } from "@/steve-model"
import { chatBusy, chatSend, endMeeting, focusItem, meeting, isPromoting, makeItem, decideCards, quoteMsg, reroute, st, stopReply, useHubEvents, useShellSelector, useUserTimezone, tm, toast, type Msg } from "@/store"
import { useMinute } from "@/todos/data"
import type { Todo } from "@/todos/model"
import { ChatQueue } from "@/queue"
import { MessageActions, type MessageMoreAction } from "@/components/affect/message-actions"
import { ComposerDecisions } from "@/thread/decide"
import { Spinner } from "@/components/ui/spinner"
import { fillTo, historyState, loadOlder, onJump, threadMsg, threadMessages, useHistory, useThreadIds, useThreadMessage } from "@/thread/history"
import { dayLabel, HistoryPanel, HistoryToggle } from "@/thread/history-panel"
import { readPos, savePos, type ReadPos } from "@/thread/topics"
import { useReplyReading } from "@/thread/use-reply-reading"
import { useChannels } from "@/thread/conversations"
import { ChannelTabs } from "@/channels/im"
import { AskChips, CancelledRouteCards, CardLink, ComposerBars, CycleReopenCards, ItemCard, OfferLine, QueuedNote, QuoteHead, Rerun, SupplementSummaries, threadDecisions, Updates } from "@/thread/parts"
import { Composer, type ComposerHandle } from "@/composer"
import { go, ItemRef, openSheet } from "@/ui"
import { cn } from "cn"
import { ArrowDownIcon, ListChecksIcon, MessageCircleIcon, MessageSquareReplyIcon, RouteIcon, Undo2Icon } from "lucide-react"
import { Component, lazy, memo, startTransition, Suspense, useCallback, useEffect, useMemo, useRef, useState, type ComponentProps, type ReactNode } from "react"
import { t as tr, useT } from "@/i18n"
import { reducedMotion } from "@/lib/motion"
import { hubBase } from "@/hub"


/** Maximum width of the central conversation column across Steve and IM views. */
export const CHAT_COLUMN_MAX_W = "max-w-[840px]"
/** Rendered height of `MsgActions` (`28px` `.ui-mac__btn` + `2px` `pt-0.5`). */
const MSG_ACTIONS_HEIGHT_PX = 30
/** Extra vertical breathing room below an active hover bar so it clears the next row cleanly. */
const MSG_ACTIONS_CLEARANCE_PX = 6
/** Single source of truth for vertical gap between main conversation rows (`VirtualList` and outer flex wrapper). */
const CHAT_ROW_GAP_PX = MSG_ACTIONS_HEIGHT_PX + MSG_ACTIONS_CLEARANCE_PX
/** Minimum overflow below the viewport (px) to treat the list as scrollable when `scrollTop` is already clamped to `0`. */
const SCROLLABLE_OVERFLOW_MIN_PX = 2

/* ═════════ 对话 ═════════ */
/* One compact bar (ST-50): who, Steve's status on avatar/tooltip, channel switcher tabs, and the way to history and Today. */
/* what each cue says, read when it plays so it is in the current language; "wary" counts what waits */
const CUES = ["input", "think", "success", "affirm", "inspect", "love", "failure"] as const
const cueLabel = (c: HeroCue): string | null => c === "wary" ? tr("pages:chat.waiting", { count: decideCards().length }) : (CUES as readonly string[]).includes(c) ? tr(`pages:chat.cue.${c as (typeof CUES)[number]}`) : null
/* what Steve is doing, by the phase the Hub reports */
const PHASES = ["route", "answer", "research", "item", "config", "supplement"] as const
const doingLabel = (phase: string) => tr(`pages:chat.doing.${(PHASES as readonly string[]).includes(phase) ? phase as (typeof PHASES)[number] : "answer"}`)

function Hero() {
  const S = st.bots.steve
  const name = S?.n ?? "Steve"
  const t = useT()
  const [label, setLabel] = useState<string | null>(null)
  useEffect(() => {
    let timer: any
    const off = onCue((c) => { clearTimeout(timer); setLabel(cueLabel(c)); if (c !== "think" && c !== "input") timer = setTimeout(() => setLabel(null), 2600) })
    return () => { off(); clearTimeout(timer) }
  }, [])
  const activity = useChatLive((s) => s.live ? "research" : s.draft?.text ? "reply" : s.thinking ? s.phase || "answer" : "")
  const doing = activity === "reply" ? t("pages:chat.doing.reply") : activity ? doingLabel(activity) : ""
  /* while he works, the work is the state; a cue only fills the quiet moments */
  const text = doing || label || t("pages:chat.idle")
  const state = doing ? "doing" : label ? "cue" : "idle"
  const statusTitle = t("pages:chat.heroStatus", { name, status: text })
  return (
    <Tooltip>
      <TooltipTrigger
        render={
          <span
            tabIndex={0}
            aria-label={statusTitle}
            className="inline-flex min-w-0 shrink-0 items-center gap-2 rounded-md focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
            data-hero="compact"
          />
        }
      >
        <span className="relative shrink-0" onDoubleClick={() => cue("love")}>
          <ActorAvatar actorId="steve" size={28} live tooltip={false} />
          <span
            className={cn(
              "pointer-events-none absolute -bottom-0.5 -right-0.5 size-2 rounded-full ring-2 ring-background",
              doing ? "bg-blue dot-running" : label ? "bg-foreground/70" : "bg-muted-foreground/45",
            )}
            aria-hidden
            data-hero-status-dot
            data-hero-state={state}
          />
        </span>
        <span className="shrink-0 type-headline">{name}</span>
        <span className="sr-only" data-hero-label>{text}</span>
      </TooltipTrigger>
      <TooltipContent side="bottom" align="start">
        {statusTitle}
      </TooltipContent>
    </Tooltip>
  )
}

/** Shared top bar for both the main conversation view and the IM view (one row on desktop, compact 2-row wrap with tabs on mobile). */
export function ChatHeaderBar({
  tabs,
  actions,
}: {
  tabs?: ReactNode
  actions?: ReactNode
}) {
  return (
    <header
      className={cn(
        "flex shrink-0 flex-wrap items-center gap-x-2 border-b border-border/70 px-3 sm:h-13 sm:flex-nowrap sm:gap-2.5 sm:px-4",
        !tabs && "h-13",
      )}
      data-chat-header
    >
      <div className={cn("flex min-w-0 shrink-0 items-center gap-2", tabs ? "h-11 sm:h-auto" : "h-auto")}>
        <MineButton />
        <Hero />
      </div>
      {tabs ? (
        <>
          <div className="flex-1 sm:hidden" />
          {/* Future scope switcher docks alongside `<ChannelTabs>` in this `flex-1` slot without shifting `<header>`. */}
          <div className="order-3 flex w-full min-w-0 items-center gap-2 pb-2 sm:order-none sm:w-auto sm:flex-1 sm:pb-0">
            {tabs}
          </div>
        </>
      ) : (
        <div className="flex-1" />
      )}
      <div className="flex shrink-0 items-center gap-1">
        {actions}
      </div>
    </header>
  )
}

/** `still`: no entrance, for the reply that takes the place of its draft */
function SteveSays({ children, sub, still }: { children: ReactNode; sub?: string; still?: boolean }) {
  return (
    <div className={cn("min-w-0 self-stretch", !still && "anim-in")} data-steve-msg>
      {sub && <div className="mb-1.5 type-label text-tertiary">{sub}</div>}
      <div className="type-chat text-foreground">{children}</div>
    </div>
  )
}

const relationLabel = (t: ReturnType<typeof useT>, kind: ItemRelationKind) => {
  switch (kind) {
    case "blocks": return t("thread:offer.relationKind.blocks")
    case "relates": return t("thread:offer.relationKind.relates")
    case "from": return t("thread:offer.relationKind.from")
  }
}

const Me = ({ t, files, refs }: { t: string; files?: RFile[]; refs?: ThreadRef[] }) => {
  const tr = useT()
  return (
    <div className="flex max-w-[80%] flex-col items-end gap-1.5 self-end anim-in" data-me-msg>
      {refs && refs.length > 0 && (
        <div className="flex flex-wrap justify-end gap-1.5" data-msg-refs>
          {refs.map((r) => (
            <button key={`${r.id}:${r.relation ?? ""}`} type="button" onClick={() => go("#/items/" + r.id)} className="cursor-pointer">
              <Badge tone="info" size="md" data-msg-ref={r.id}>
                <span className="font-mono">{r.id}</span>
                {r.title ? ` · ${r.title.slice(0, 20)}${r.title.length > 20 ? "…" : ""}` : ""}
                {r.relation ? ` (${relationLabel(tr, r.relation)})` : ""}
              </Badge>
            </button>
          ))}
        </div>
      )}
      <Files files={files} align="end" />
      {(t !== "（附件）" || !files?.length) && (
        <div className="min-w-0 max-w-full rounded-2xl rounded-br-md bg-secondary px-3.5 py-2 type-chat text-foreground">
          <Markdown text={t} />
        </div>
      )}
    </div>
  )
}

/* the actions under Steve's replies (affectUI Message Actions): copy, quote, and the corrections of thread routing (§3.5).
 * Regenerate, rating and read-aloud are left out: Steve has nothing behind them */
/* on a touch screen (no hover) the actions show under the latest message only; tapping another one shows its own */
const TOUCH_LAST = "[@media(hover:none)]:opacity-100"
function MsgActions({ m, last }: { m: Msg; last: boolean }) {
  const fromChat = !!m.item && (m.steps?.route?.kind === "item" || !!m.updates?.length) && !m.update
  const promoting = useShellSelector(() => isPromoting(m))
  const canItem = !m.item && (!!m.chat || m.steps?.route?.kind === "research" || m.steps?.route?.kind === "answer")
  const t = useT()
  const more: MessageMoreAction[] = [
    ...(m.id ? [{ key: "quote", label: m.item ? t("pages:chat.quoteTo", { item: m.item }) : t("pages:chat.quote"), icon: <MessageSquareReplyIcon strokeWidth={1.75} />, onClick: () => quoteMsg(m.id!), attrs: { "data-quote-reply": "" } }] : []),
    ...(canItem ? [{ key: "item", label: t("pages:chat.makeItem"), icon: <ListChecksIcon strokeWidth={1.75} />, onClick: () => makeItem(m), disabled: promoting, attrs: { "data-make-item": "" } }] : []),
    ...(fromChat ? [{ key: "inline", label: t("pages:chat.toInline"), icon: <MessageCircleIcon strokeWidth={1.75} />, onClick: () => void reroute(m, "inline"), attrs: { "data-to-inline": "" } }] : []),
  ]
  return (
    <div className={cn("pointer-events-none absolute top-full left-0 right-0 flex items-center gap-2 pt-0.5 opacity-0 transition-opacity [&_button]:pointer-events-auto focus-within:opacity-100 group-hover/sm:opacity-100 group-focus-within/sm:opacity-100", last && TOUCH_LAST)} data-msg-actions>
      <div className="min-w-0 flex-1">
        <MessageActions text={m.t ?? ""} actions={["copy"]} quiet={false} label={t("pages:chat.msgActions")} copyLabels={{ copy: t("common:action.copy"), copied: t("common:action.copied") }} more={more} />
      </div>
      {m.created && (
        <time className="shrink-0 type-footnote tabular-nums text-tertiary" dateTime={new Date(m.created).toISOString()} data-msg-time>
          {tm(m.created)}
        </time>
      )}
    </div>
  )
}

/* the menu on your own messages: quote it, or send it somewhere else than the router did */
function MeActions({ m, last }: { m: Msg; last: boolean }) {
  const t = useT()
  const [toItem, setToItem] = useState(false), [id, setId] = useState("")
  if (!m.id) return null
  const send = () => { const v = id.trim().toUpperCase().replace(/^#/, ""); if (!/^[A-Z]{1,6}-\d+$/.test(v)) { toast(t("pages:chat.badId")); return } setToItem(false); setId(""); void reroute(m, "item:" + v) }
  return (
    <div className={cn("absolute top-full right-0 flex items-center gap-0.5 pt-0.5 opacity-0 transition-opacity focus-within:opacity-100 group-hover/me:opacity-100 group-focus-within/me:opacity-100", last && TOUCH_LAST)} data-me-actions>
      {m.created && (
        <time className="mr-1 type-footnote tabular-nums text-tertiary" dateTime={new Date(m.created).toISOString()} data-msg-time>
          {tm(m.created)}
        </time>
      )}
      <Tooltip><TooltipTrigger render={<Button variant="ghost" size="icon-xs" aria-label={t("pages:chat.quote")} className="text-muted-foreground" onClick={() => quoteMsg(m.id!)} />}><MessageSquareReplyIcon /></TooltipTrigger><TooltipContent>{t("pages:chat.quote")}</TooltipContent></Tooltip>
      <DropdownMenu>
        <DropdownMenuTrigger render={<Button variant="ghost" size="icon-xs" aria-label={t("pages:chat.reroute")} className="text-muted-foreground" data-reroute-menu />}><RouteIcon /></DropdownMenuTrigger>
        <DropdownMenuContent align="end" className="min-w-44">
          <div className="px-2 pb-1 pt-1.5 type-label text-tertiary">{t("pages:chat.rerouteMenu")}</div>
          <DropdownMenuItem onClick={() => void reroute(m, "inline")} data-reroute="inline">{t("pages:chat.inline")}</DropdownMenuItem>
          <DropdownMenuItem onClick={() => void reroute(m, "item")} data-reroute="item">{t("pages:chat.asItem")}</DropdownMenuItem>
          <DropdownMenuItem onClick={() => setToItem(true)} data-reroute="supplement">{t("pages:chat.toItem")}</DropdownMenuItem>
        </DropdownMenuContent>
      </DropdownMenu>
      <Popover open={toItem} onOpenChange={setToItem}>
        <PopoverTrigger nativeButton={false} render={<span className="size-0" aria-hidden />} />
        <PopoverContent align="end" className="w-64 gap-3 p-3" data-reroute-popover>
          <div className="type-body font-medium">{t("pages:chat.whichItem")}</div>
          <Input autoFocus placeholder="ST-12" value={id} onChange={(e) => setId(e.target.value)} onKeyDown={(e) => e.key === "Enter" && send()} className="font-mono" data-reroute-item />
          <div className="flex justify-end gap-2"><Button size="sm" variant="ghost" onClick={() => setToItem(false)}>{t("common:action.cancel")}</Button><Button size="sm" onClick={send}>{t("pages:chat.send")}</Button></div>
        </PopoverContent>
      </Popover>
    </div>
  )
}

function DigestBotStateReader({
  wsId,
  onState,
}: {
  wsId: string
  onState: (state: DigestState | null) => void
}) {
  const mountedRef = useRef(true)
  useEffect(() => {
    mountedRef.current = true
    return () => {
      mountedRef.current = false
    }
  }, [])

  const fetchState = useCallback(() => {
    digestBotApi.get().then(
      (res) => {
        if (!mountedRef.current) return
        onState(res.digest_state ?? (res.schedule_id ? { state: "running" } : { state: "unbound" }))
      },
      () => {
        if (mountedRef.current) onState(null)
      },
    )
  }, [onState])

  useEffect(() => {
    fetchState()
  }, [wsId, fetchState])

  useHubEvents(["digest", "schedule", "settings"], fetchState, 400)
  return null
}

/** Deduplicate paired visibilitychange(hidden) + pagehide leave signals into one PUT /seen. */
const LEAVE_SEEN_DEDUPE_MS = 2_000

function AttentionSinceReader({
  wsId,
  onLoadStart,
  onSince,
}: {
  wsId: string
  onLoadStart?: () => void
  onSince: (since: AttentionSinceResponse | null) => void
}) {
  useEffect(() => {
    let cancelled = false
    let controller: AbortController | null = null
    let seq = 0
    const client = attentionApi.forWorkspace(wsId)

    const load = () => {
      onLoadStart?.()
      controller?.abort()
      const nextController = new AbortController()
      controller = nextController
      const mySeq = ++seq
      client.since(nextController.signal).then(
        (res) => {
          if (cancelled || nextController.signal.aborted || mySeq !== seq) return
          if (!res || typeof res.show !== "boolean") {
            onSince(null)
            return
          }
          onSince(res)
          if (res.seen_at == null) {
            void client.seen().catch(() => {})
          }
        },
        () => {
          if (cancelled || nextController.signal.aborted || mySeq !== seq) return
          onSince(null)
        },
      )
    }

    load()
    const onVis = () => {
      if (document.visibilityState === "visible") load()
    }
    document.addEventListener("visibilitychange", onVis)
    return () => {
      cancelled = true
      controller?.abort()
      document.removeEventListener("visibilitychange", onVis)
    }
  }, [wsId, onLoadStart, onSince])
  return null
}

type Anchor = { id: string; created: number; offset: number }

/** Capture the visible message before a patch or an older page changes the rows. */
class ReadingPosition extends Component<{
  rows: readonly unknown[]
  capture: () => Anchor | null
  restore: (anchor: Anchor) => void
  children: ReactNode
}> {
  getSnapshotBeforeUpdate(previous: Readonly<this["props"]>) {
    return previous.rows === this.props.rows ? null : this.props.capture()
  }

  componentDidUpdate(_previous: Readonly<this["props"]>, _state: unknown, anchor: Anchor | null) {
    if (anchor) this.props.restore(anchor)
  }

  render() { return this.props.children }
}
const FLASH_MS = 1600
const SCROLL_DRIFT_TOLERANCE_PX = 2
const PRESERVE_SETTLE_MS = 150
const PRESERVE_ALIGNED_FRAMES = 3
const PRESERVE_MAX_FRAMES = 30
type AutoScrollSnapshot = { top: number; height: number; client: number }
const ME_BUBBLE_PADDING_Y_PX = 16
const CHAT_LINE_HEIGHT_PX = 26
const CHAT_BLANK_LINE_PX = 12
const CHAT_MIN_ROW_HEIGHT_PX = 26
/** Nominal character width budget per line for `estimateMessage` in the 840px column (narrower for 80%-capped owner bubbles). */
const ME_ESTIMATE_COLUMNS = 60
const STEVE_ESTIMATE_COLUMNS = 80
const estimateMessage = ({ m }: { m: Msg }) => {
  // Count hard line breaks and block spacing too. Capping every reply at a
  // small estimate moves the history by whole viewports when a long row lands.
  let height = m.k === "me" ? ME_BUBBLE_PADDING_Y_PX : 0
  const columns = m.k === "me" ? ME_ESTIMATE_COLUMNS : STEVE_ESTIMATE_COLUMNS
  for (const line of (m.t ?? "").split("\n")) {
    height += line.trim() ? Math.ceil(line.length / columns) * CHAT_LINE_HEIGHT_PX : CHAT_BLANK_LINE_PX
  }
  return Math.max(CHAT_MIN_ROW_HEIGHT_PX, height)
}

/** your conversation with Steve; a channel's conversations are the IM page's (channels/im.tsx) */
const Onboarding = lazy(() => import("@/onboarding").then((m) => ({ default: m.Onboarding })))

function ChatTargetReconciler({
  ready,
  target,
  todosReady,
  todoIds,
  onClear,
}: {
  ready: boolean
  target: SelectedChatTarget
  todosReady: boolean
  todoIds: readonly string[]
  onClear: () => void
}) {
  useViewKinds(["item", "session", "decision"])
  const items = getItems()
  const decisions = openDecisions()
  const sessions = sessionViews()

  useEffect(() => {
    if (!ready) return
    const next = reconcileSelectedChatTarget(target, {
      ready,
      todosReady,
      itemIds: new Set(items.map((i) => i.id)),
      decisionIds: new Set(decisions.map((d) => d.id)),
      todoIds: new Set(todoIds),
      sessionIds: new Set(sessions.map((s) => s.id)),
    })
    if (!next) onClear()
  }, [ready, target, todosReady, todoIds, items, decisions, sessions, onClear])

  return null
}

export const ChatView = memo(function ChatView() {
  useEffect(() => {
    preloadMarkdown()
  }, [])
  const { channels, error: channelsError, retry: retryChannels } = useChannels()
  useShellSelector(() => st.bots.steve)
  const focusId = useShellSelector(() => st.focus?.item)
  useItemView(focusId)
  useShellSelector(() => `${st.ready}|${st.onboard}|${st.quote ?? ""}|${focusId ?? ""}|${st.hold?.item ?? ""}|${hubBase()}|${st.workspace?.id ?? ""}`)
  const S = st.bots.steve
  const t = useT()
  const { more, ended, loading } = useHistory()
  const ids = useThreadIds(true)
  const thread = useMemo(threadMessages, [ids])
  const list: Msg[] = thread
  const hasMessages = list.length > 0
  const entries = useMemo(() => list.map((m, index) => ({ id: m.id ?? m.clientId ?? String(index), m, index })), [list])
  const virtual = useRef<Virtualizer<HTMLDivElement, HTMLDivElement>>(null)
  const entryIndex = useRef(entries); entryIndex.current = entries
  const inThread = useMemo(() => threadDecisions(list), [list])
  const scroller = useRef<HTMLDivElement>(null), composer = useRef<ComposerHandle | null>(null), top = useRef<HTMLDivElement>(null)
  useReplyReading(scroller, ids)
  const posKey = st.workspace?.id ?? ""
  const wsId = st.workspace?.id ?? null
  const storage = safeSessionStorage()
  const [initialTargetEntry] = useState(() => readStoredChatTargetEntry(storage, wsId, Date.now()))
  const [selectedTarget, setSelectedTarget] = useState<SelectedChatTarget | null>(initialTargetEntry.target)
  const selectedTargetRef = useRef<SelectedChatTarget | null>(selectedTarget)
  selectedTargetRef.current = selectedTarget
  const selectedTargetSetAtRef = useRef<number | null>(initialTargetEntry.savedAt)
  const [loadedTargetWs, setLoadedTargetWs] = useState<string | null>(wsId)
  const [todoSummary, setTodoSummary] = useState<ChatTodosSummary>({
    todoIds: [],
    todosReady: false,
    counts: { decide: 0, mine: 0, running: 0, idle: 0, done_today: 0 },
  })
  const userTz = useUserTimezone()?.effective || ""
  const todayTz = resolveTodayTz(userTz)
  const now = useMinute()
  const isWide = useWide()

  const [wsTodos, setWsTodos] = useState<Todo[] | null>(null)
  const [agenda, setAgenda] = useState<Agenda | null>(null)
  const [calError, setCalError] = useState<string | null>(null)
  const [calLoaded, setCalLoaded] = useState(false)
  const [digestState, setDigestState] = useState<DigestState | null>(null)
  const [awaySince, setAwaySince] = useState<AttentionSinceResponse | null>(null)
  const [awayDismissed, setAwayDismissed] = useState(false)
  const [expandedUpcoming, setExpandedUpcoming] = useState(false)
  const isWsOwner = useShellSelector(isWorkspaceOwner)
  const awayLoadedRef = useRef(false)
  const lastLeaveSeenAtRef = useRef(0)

  useEffect(() => {
    setAgenda(null)
    setCalError(null)
    setCalLoaded(false)
    setDigestState(null)
    setAwaySince(null)
    setAwayDismissed(false)
    awayLoadedRef.current = false
    lastLeaveSeenAtRef.current = 0
    setExpandedUpcoming(false)
  }, [wsId])

  useEffect(() => {
    if (!isWsOwner) setDigestState(null)
  }, [isWsOwner])

  const handleAwayLoadStart = useCallback(() => {
    awayLoadedRef.current = false
  }, [])

  const handleAwaySince = useCallback((res: AttentionSinceResponse | null) => {
    setAwaySince(res)
    if (res !== null) {
      awayLoadedRef.current = true
      if (res.show) setAwayDismissed(false)
    }
  }, [])

  const todayModel = useMemo(
    () =>
      buildTodayChecklistModel({
        events: agenda?.events ?? [],
        todos: wsId ? (wsTodos ?? []) : [],
        nowMs: now,
        tz: todayTz,
        expandedUpcoming,
      }),
    [agenda, wsTodos, wsId, now, todayTz, expandedUpcoming],
  )
  const calendarConnected = !(
    wsId &&
    (Boolean(calError) || (calLoaded && (agenda?.calendars?.length ?? 0) === 0))
  )

  const openedAtRef = useRef(performance.now())
  const firstActionRecordedRef = useRef(false)
  const recordFirstAction = useCallback(() => {
    if (firstActionRecordedRef.current) return
    firstActionRecordedRef.current = true
    recordFirstActionMs(performance.now() - openedAtRef.current)
  }, [])

  const lastAttentionTelemetryRef = useRef("")
  useEffect(() => {
    if (!st.ready || !todoSummary.todosReady) return
    const rows = {
      decide: todoSummary.counts.decide,
      mine: todoSummary.counts.mine,
      running: todoSummary.counts.running,
      idle: todoSummary.counts.idle,
      done_today: todoSummary.counts.done_today,
      overdue: todayModel.overdue.length,
      upcoming: todayModel.upcoming.length,
    }
    const key = `${wsId ?? ""}:${rows.decide},${rows.mine},${rows.running},${rows.idle},${rows.done_today},${rows.overdue},${rows.upcoming}`
    if (lastAttentionTelemetryRef.current === key) return
    lastAttentionTelemetryRef.current = key
    recordAttentionRows(rows)
  }, [st.ready, wsId, todoSummary, todayModel.overdue.length, todayModel.upcoming.length])

  const awayUnreadRef = useRef(false)
  awayUnreadRef.current = Boolean(awaySince?.show && !awayDismissed)
  useEffect(() => {
    if (!wsId) return
    const client = attentionApi.forWorkspace(wsId)
    const markOnLeave = () => {
      if (!awayLoadedRef.current || awayUnreadRef.current) return
      const at = Date.now()
      if (at - lastLeaveSeenAtRef.current < LEAVE_SEEN_DEDUPE_MS) return
      lastLeaveSeenAtRef.current = at
      void client.seen(undefined, { keepalive: true }).catch(() => {})
    }
    const onVis = () => {
      if (document.visibilityState === "hidden") markOnLeave()
      else if (document.visibilityState === "visible") lastLeaveSeenAtRef.current = 0
    }
    document.addEventListener("visibilitychange", onVis)
    window.addEventListener("pagehide", markOnLeave)
    return () => {
      document.removeEventListener("visibilitychange", onVis)
      window.removeEventListener("pagehide", markOnLeave)
    }
  }, [wsId])

  const handleDismissAway = useCallback(() => {
    setAwayDismissed(true)
    recordFirstAction()
    if (wsId) {
      void attentionApi.forWorkspace(wsId).seen().catch(() => {})
    }
  }, [wsId, recordFirstAction])

  useEffect(() => {
    clearNoticesRequest()
    return () => clearNoticesRequest()
  }, [wsId])

  useEffect(() => {
    if (loadedTargetWs === wsId) return
    const entry = readStoredChatTargetEntry(storage, wsId, Date.now())
    selectedTargetSetAtRef.current = entry.savedAt
    setLoadedTargetWs(wsId)
    setSelectedTarget(entry.target)
  }, [loadedTargetWs, wsId, storage])

  useEffect(() => {
    if (!selectedTarget) return
    const onVis = () => {
      if (document.visibilityState !== "visible") return
      const currentNow = Date.now()
      if (isChatTargetExpired(selectedTargetSetAtRef.current, currentNow)) {
        selectedTargetSetAtRef.current = null
        setSelectedTarget(null)
        writeStoredChatTarget(storage, wsId, null, currentNow)
      }
    }
    document.addEventListener("visibilitychange", onVis)
    return () => document.removeEventListener("visibilitychange", onVis)
  }, [selectedTarget, storage, wsId])

  const clearSelectedTarget = useCallback(() => {
    selectedTargetSetAtRef.current = null
    setSelectedTarget(null)
    writeStoredChatTarget(storage, wsId, null, Date.now())
  }, [storage, wsId])

  const handleOpenNotices = useCallback((noticeRef?: string) => {
    clearSelectedTarget()
    showNotices(noticeRef)
  }, [clearSelectedTarget])

  const handleOpenToday = useCallback(() => {
    recordFirstAction()
    clearSelectedTarget()
    openRail()
  }, [recordFirstAction, clearSelectedTarget])

  const handleOpenNoticeItem = useCallback((itemId: string) => {
    const existing = getItem(itemId)
    if (!existing) {
      go("#/items/" + itemId)
      return
    }
    const openDec = openDecisions().find(
      (d) =>
        d.item_id === itemId &&
        d.status === "open" &&
        d.tier === "decide" &&
        !isMemDecision(d),
    )
    const at = Date.now()
    selectedTargetSetAtRef.current = at
    clearNoticesRequest()
    const next = targetFromItemId(itemId, {
      decisionId: openDec?.id ?? null,
      sessionId: existing.ss?.[0] ?? null,
      doneToday: existing.st === "done",
      previous: selectedTargetRef.current,
    })
    selectedTargetRef.current = next
    setSelectedTarget(next)
    writeStoredChatTarget(storage, wsId, next, at)
    openRail()
    requestAnimationFrame(() => {
      document
        .querySelector(`[data-chat-todo-row="${CSS.escape(next.key)}"]`)
        ?.scrollIntoView({ behavior: reducedMotion() ? "auto" : "smooth", block: "nearest" })
    })
  }, [storage, wsId])

  const handleSelectRow = useCallback(
    (row: ChatTodoRow) => {
      recordFirstAction()
      const at = Date.now()
      selectedTargetSetAtRef.current = at
      clearNoticesRequest()
      setSelectedTarget((prev) => {
        const next = targetFromTodoRow(row, prev)
        writeStoredChatTarget(storage, wsId, next, at)
        return next
      })
      openRail()
    },
    [recordFirstAction, storage, wsId],
  )

  const handleSelectTab = useCallback(
    (tab: ChatRightTab) => {
      recordFirstAction()
      const at = Date.now()
      setSelectedTarget((prev) => {
        if (!prev || prev.tab === tab) return prev
        selectedTargetSetAtRef.current = at
        const next = { ...prev, tab }
        writeStoredChatTarget(storage, wsId, next, at)
        return next
      })
    },
    [recordFirstAction, storage, wsId],
  )

  const processMemory = useMemo<ProcessMemory>(() => new Map(), [posKey])
  /* where you were reading last time (ST-50): reopening there, the page does not start at the bottom first */
  const saved = useRef<ReadPos | null | undefined>(undefined)
  if (saved.current === undefined) saved.current = readPos(posKey)
  const stuck = useRef(!saved.current || saved.current.bottom), [unread, setUnread] = useState(false)
  // Reopening an old position is a reading action, just like a history jump.
  // Resizing the virtual sizer while it mounts must not turn it into follow mode.
  const held = useRef(!stuck.current), towardLatest = useRef(false)
  const restoring = useRef(!stuck.current)
  const restoreCancelled = useRef(false)
  /* new messages since you left the bottom: everything said after the latest one you had */
  const leftAt = useRef(0)
  /* where a jump came from (ST-50): back to that message, or to the latest when you were there */
  const [back, setBack] = useState<Anchor | "latest" | null>(null)
  const [flash, setFlash] = useState<string | null>(null)
  const preserving = useRef<Anchor | null>(null)
  const cancelPreserveOnScroll = useRef(false)
  const autoScroll = useRef<AutoScrollSnapshot | null>(null)
  const jumpRequest = useRef<symbol | null>(null)
  /* handlers set up once read the list as it is now */
  const shown = useRef(list); shown.current = list
  const latest = () => shown.current.findLast((m) => m.created)?.created ?? 0
  const snapshotScroll = (el: HTMLElement): AutoScrollSnapshot => ({ top: el.scrollTop, height: el.scrollHeight, client: el.clientHeight })
  const recordAutoScroll = useCallback(() => {
    const el = scroller.current
    if (!el || (!restoring.current && !cancelPreserveOnScroll.current)) return
    autoScroll.current = snapshotScroll(el)
  }, [])
  const stopPreserving = () => { preserving.current = null; cancelPreserveOnScroll.current = false; autoScroll.current = null }
  const cancelRestore = () => { restoreCancelled.current = true; restoring.current = false; stopPreserving() }
  const isExternalScroll = (el: HTMLElement): boolean => {
    const expected = autoScroll.current
    if (!expected) return false
    const next = snapshotScroll(el)
    if (Math.abs(next.top - expected.top) <= SCROLL_DRIFT_TOLERANCE_PX) {
      autoScroll.current = next
      return false
    }
    // Clamping when content shrinks or the viewport grows is layout-driven, not a user scroll.
    const maxTop = Math.max(0, next.height - next.client)
    if (expected.top > maxTop + SCROLL_DRIFT_TOLERANCE_PX && Math.abs(next.top - maxTop) <= SCROLL_DRIFT_TOLERANCE_PX) {
      autoScroll.current = next
      return false
    }
    return true
  }
  const scrollToEnd = () => {
    // The live reply is outside the virtual list. Use the actual content end, not a
    // virtualizer command that keeps reconciling offsets as draft lines arrive.
    const el = scroller.current
    if (el) el.scrollTop = el.scrollHeight
  }
  const bottom = () => {
    const jump = !stuck.current && virtual.current?.scrollElement ? virtual.current : null
    cancelRestore()
    stuck.current = true; held.current = false; towardLatest.current = false
    setUnread(false); setBack(null)
    // Let the virtualizer supersede a history scroll and settle the newly mounted tail.
    if (jump) jump.scrollToEnd()
    else scrollToEnd()
  }
  /** the first message showing at the top of the list, and how far below the top it starts */
  const anchorNow = (): Anchor | null => {
    const el = scroller.current; if (!el) return null
    const top0 = el.getBoundingClientRect().top
    for (const x of el.querySelectorAll<HTMLElement>("[data-msg]")) {
      const r = x.getBoundingClientRect(), id = x.dataset.msg, m = id ? shown.current.find((y) => y.id === id) : undefined
      if (r.bottom > top0 + 1 && m?.created) return { id: m.id!, created: m.created, offset: r.top - top0 }
    }
    return null
  }
  const leave = () => { if (stuck.current) leftAt.current = latest(); stuck.current = false }
  // An explicit quote jump or drill-down is a reading action, not a request to follow.
  const hold = () => { cancelRestore(); leave(); held.current = true; towardLatest.current = false }
  useEffect(() => {
    if (stuck.current) bottom()
    else if (restoring.current) return
    // A viewport that now fits every message has no unseen content. A small gap
    // during a history prepend is not enough to resume following: the virtual
    // sizer and its scroll correction can land in separate layout passes.
    else if (!held.current && scroller.current && scroller.current.scrollHeight <= scroller.current.clientHeight) bottom()
    else if (list.some((m) => m.created && m.created > leftAt.current && m.k !== "thinking")) setUnread(true)
  }, [list.length, list.at(-1)?.id])
  const preserveAnchor = (anchor: Anchor, cancelOnScroll = false) => {
    if (preserving.current === anchor) return
    preserving.current = anchor
    cancelPreserveOnScroll.current = cancelOnScroll
    autoScroll.current = null
    const selector = `[data-msg="${CSS.escape(anchor.id)}"]`
    const settleAt = performance.now() + PRESERVE_SETTLE_MS
    let index = -1, aligned = 0, frames = 0
    const position = () => {
      const el = scroller.current, list = virtual.current
      if (preserving.current !== anchor || !el || !list) return
      if (frames > 0 && cancelPreserveOnScroll.current && isExternalScroll(el)) { stopPreserving(); return }
      // A page prepend can move this key while the previous layout is settling.
      if (entryIndex.current[index]?.id !== anchor.id) {
        index = entryIndex.current.findIndex((row) => row.id === anchor.id)
        if (index < 0) { bottom(); return }
      }
      const row = el.querySelector<HTMLElement>(selector)
      const item = row && list.getVirtualItems().find((item) => item.index === index)
      // The outer row's DOM position can lag a new virtual range. Measure only
      // the message's local offset (e.g. after a date divider) inside that row.
      const offset = row && item ? item.start + row.offsetTop - anchor.offset : list.getOffsetForIndex(index, "start")?.[0]
      const moved = offset !== undefined && Math.abs(el.scrollTop - offset) > 1
      if (moved) list.scrollToOffset(offset)
      if (cancelPreserveOnScroll.current) autoScroll.current = snapshotScroll(el)
      const landed = item && row && !moved && Math.abs(row.getBoundingClientRect().top - el.getBoundingClientRect().top - anchor.offset) <= 1
      aligned = landed ? aligned + 1 : 0
      if ((aligned < PRESERVE_ALIGNED_FRAMES || performance.now() < settleAt) && ++frames < PRESERVE_MAX_FRAMES) requestAnimationFrame(position)
      else stopPreserving()
    }
    // Try in the same commit as the prepend. Keep reconciling on later frames
    // if newly mounted rows still need to be measured.
    position()
  }
  /* rendered Markdown and folded steps grow after the first scroll: stay at the bottom until the user scrolls away */
  useEffect(() => {
    const el = scroller.current, inner = el?.firstElementChild; if (!el || !inner) return
    if (restoring.current) autoScroll.current = snapshotScroll(el)
    const gap = () => el.scrollHeight - el.scrollTop - el.clientHeight
    const near = () => {
      if (!restoring.current && !stuck.current && towardLatest.current && gap() < 40) bottom()
    }
    const onScroll = () => {
      if ((restoring.current || cancelPreserveOnScroll.current) && isExternalScroll(el)) cancelRestore()
      near()
    }
    // A scroll begun in the bounded process must never change the outer conversation's follow mode.
    const inProcess = (e: Event) => (e.target as HTMLElement)?.closest?.("[data-chat-process-scroll]")
    // Handles every upward-scroll input (wheel, keyboard PageUp/ArrowUp/Home, touch swipe, scrollbar drag).
    // Also leaves follow mode when content overflows even if `scrollTop` is 0 at handler entry (e.g. a passive
    // compositor wheel clamping `scrollTop` to 0 beforehand, or an upward key/wheel input while already at 0);
    // short non-scrollable chats stay pinned because `gap()` is <= 0.
    const upward = () => {
      cancelRestore()
      if (el.scrollTop > 0 || gap() >= SCROLLABLE_OVERFLOW_MIN_PX) {
        towardLatest.current = false
        leave()
      }
    }
    const downward = () => { cancelRestore(); towardLatest.current = true; if (!stuck.current && gap() < 40) bottom() }
    let y = 0
    const wheel = (e: WheelEvent) => { if (!inProcess(e)) { if (e.deltaY < 0) upward(); else if (e.deltaY > 0) downward() } }
    const dragScrollbar = (e: PointerEvent) => {
      if (e.target === el && e.clientX >= el.getBoundingClientRect().left + el.clientWidth) {
        upward()
        towardLatest.current = true
      }
    }
    const touch = (e: TouchEvent) => { y = e.touches[0]?.clientY ?? 0 }
    const swipe = (e: TouchEvent) => { const next = e.touches[0]?.clientY ?? y; if (!inProcess(e)) { if (next > y) upward(); else if (next < y) downward() } y = next }
    const key = (e: KeyboardEvent) => {
      if (inProcess(e)) return
      if (["PageUp", "ArrowUp", "Home"].includes(e.key)) upward()
      else if (["PageDown", "ArrowDown", "End"].includes(e.key)) downward()
    }
    el.addEventListener("wheel", wheel, { passive: true }); el.addEventListener("pointerdown", dragScrollbar); el.addEventListener("touchstart", touch, { passive: true }); el.addEventListener("touchmove", swipe, { passive: true }); el.addEventListener("scroll", onScroll); el.addEventListener("keydown", key)
    window.addEventListener("steve-open-steps", hold)
    const unfold = (e: Event) => {
      const toggle = (e.target as HTMLElement).closest?.<HTMLElement>("[data-steps-toggle]")
      if (!toggle) return
      const wasFollowing = stuck.current
      // Holding the scroll position is immediate; the jump affordance doesn't
      // have to re-render the conversation and rail in the click task.
      if (wasFollowing) startTransition(() => setBack(prev => prev ?? "latest"))
      hold()
      // Unfolding the latest run reveals its bounded panel before we hold the reading position.
      if (wasFollowing) requestAnimationFrame(() => {
        if (stuck.current || toggle.getAttribute("aria-expanded") !== "true") return
        const panel = document.getElementById(toggle.getAttribute("aria-controls") ?? "")
        const excess = panel ? panel.getBoundingClientRect().bottom - el.getBoundingClientRect().bottom + 48 : 0
        if (excess > 0) el.scrollTop += excess
      })
    }
    el.addEventListener("click", unfold)
    let height = el.clientHeight
    const ro = new ResizeObserver(() => {
      const grew = el.clientHeight > height
      height = el.clientHeight
      if (stuck.current) {
        if (gap() >= 2) scrollToEnd()
      } else if (grew && !held.current && !restoring.current && gap() < 2) {
        // The latest message is visible again because the viewport grew, not
        // because a virtual history resize temporarily reduced the scroll gap.
        bottom()
      }
    }); ro.observe(inner); ro.observe(el)
    return () => { ro.disconnect(); el.removeEventListener("wheel", wheel); el.removeEventListener("pointerdown", dragScrollbar); el.removeEventListener("touchstart", touch); el.removeEventListener("touchmove", swipe); el.removeEventListener("scroll", onScroll); el.removeEventListener("keydown", key); window.removeEventListener("steve-open-steps", hold); el.removeEventListener("click", unfold) }
  }, [])
  /* the top of the list: the conversation before what was loaded comes in (yours only) */
  useEffect(() => {
    const el = scroller.current, t = top.current; if (!el || !t) return
    const io = new IntersectionObserver((es) => {
      if (!es[0]?.isIntersecting || stuck.current || restoring.current || !historyState().more || historyState().loading) return
      void loadOlder()
    }, { root: el, rootMargin: "300px 0px 0px 0px" })
    io.observe(t); return () => io.disconnect()
  }, [hasMessages])
  /* a jump (a search hit, a topic, a quote): load what lies between, show the message, offer the way back */
  const go2 = useRef<(id: string, created?: number) => void>(() => {})
  go2.current = async (id, created) => {
    const request = Symbol()
    jumpRequest.current = request
    const el = scroller.current
    const atEnd = el && el.scrollHeight - el.scrollTop - el.clientHeight < 2
    const from: Anchor | "latest" | null = stuck.current || atEnd ? "latest" : anchorNow()
    hold()
    if (!list.some((m) => m.id === id) && created != null) await fillTo(created)
    requestAnimationFrame(() => requestAnimationFrame(() => {
      if (jumpRequest.current !== request) return
      jumpRequest.current = null
      const index = entryIndex.current.findIndex((row) => row.id === id)
      if (index < 0) { toast(tr("pages:chat.notInThread")); return }
      // Paging preserves the old anchor until the virtual list can resolve the new one.
      stopPreserving()
      virtual.current?.scrollToIndex(index, { align: "center" })
      setBack((b) => b ?? from); setFlash(id)
    }))
  }
  useEffect(() => onJump(({ id, created }) => void go2.current(id, created)), [])
  useEffect(() => { if (!flash) return; const t = setTimeout(() => setFlash(null), FLASH_MS); return () => clearTimeout(t) }, [flash])
  /* where you were reading, kept across reloads (with the draft, which the composer keeps) */
  const restored = useRef(false)
  useEffect(() => {
    if (restored.current || !st.ready || !list.length) return
    restored.current = true
    const pos = saved.current
    if (!pos || pos.bottom || restoreCancelled.current) return
    leftAt.current = latest()
    const show = () => {
      const el = scroller.current
      if (restoreCancelled.current) return
      if (!el || (restoring.current && isExternalScroll(el))) {
        cancelRestore()
        return
      }
      restoring.current = false
      autoScroll.current = null
      if (entryIndex.current.some((row) => row.id === pos.id)) {
        preserveAnchor(pos, true)
        setBack("latest")
      } else {
        bottom()
      }
    }
    if (list.some((m) => m.id === pos.id)) requestAnimationFrame(show)
    else void fillTo(pos.created).then(() => requestAnimationFrame(() => requestAnimationFrame(show)))
  }, [st.ready, list.length])
  useEffect(() => {
    const el = scroller.current; if (!el) return
    let t: any
    const save = () => {
      if (!restored.current || restoring.current) return
      if (stuck.current) savePos(posKey, { bottom: true })
      else {
        const a = preserving.current ?? anchorNow()
        if (a) savePos(posKey, { bottom: false, ...a })
      }
    }
    const later = () => { clearTimeout(t); t = setTimeout(save, 300) }
    el.addEventListener("scroll", later, { passive: true }); window.addEventListener("pagehide", save)
    return () => { clearTimeout(t); save(); el.removeEventListener("scroll", later); window.removeEventListener("pagehide", save) }
  }, [posKey])
  const lastMe = list.findLast((m) => m.k === "me")?.id, lastSteve = list.findLast((m) => m.k === "steve" && !m.notice)?.id
  const fresh = unread ? list.filter((m) => m.created && m.created > leftAt.current && m.k !== "thinking").length : 0
  return (
    <div className="relative flex h-full min-h-0 overflow-hidden text-foreground" data-chat-page>
      {wsId && (
        <>
          <WorkspaceTodosReader onTodos={setWsTodos} />
          <CalendarRangeReader
            key={`cal:${wsId}`}
            from={todayModel.todayDay}
            to={todayModel.tomorrowDay}
            userTz={userTz}
            onAgenda={setAgenda}
            onError={setCalError}
            onLoaded={setCalLoaded}
          />
          {isWsOwner && <DigestBotStateReader key={`bot:${wsId}`} wsId={wsId} onState={setDigestState} />}
          <AttentionSinceReader
            key={`since:${wsId}`}
            wsId={wsId}
            onLoadStart={handleAwayLoadStart}
            onSince={handleAwaySince}
          />
        </>
      )}
      {isWide && (
        <ChatTodosPane
          selectedKey={selectedTarget?.key ?? null}
          onSelectRow={handleSelectRow}
          onSummary={setTodoSummary}
          tz={todayTz}
          todos={wsTodos}
          todayModel={todayModel}
          calendarConnected={calendarConnected}
          digestState={digestState}
          awaySince={awaySince}
          awayDismissed={awayDismissed}
          onDismissAway={handleDismissAway}
          onOpenToday={handleOpenToday}
          onFirstAction={recordFirstAction}
        />
      )}
      {selectedTarget && loadedTargetWs === wsId && <ChatTargetReconciler ready={st.ready} target={selectedTarget} todosReady={todoSummary.todosReady} todoIds={todoSummary.todoIds} onClear={clearSelectedTarget} />}
      <div className="relative flex min-w-0 flex-1 flex-col">
      <ChatHeaderBar
        tabs={channels?.length ? <ChannelTabs channels={channels} current="steve" /> : undefined}
        actions={<><HistoryToggle /><RailToggle /></>}
      />
      {channelsError && <div role="alert" className={cn("mx-auto flex w-full items-center gap-2 px-4 type-footnote text-destructive sm:px-6", CHAT_COLUMN_MAX_W)}>{channelsError}<Button size="xs" variant="ghost" onClick={retryChannels}>{t("common:action.retry")}</Button></div>}
      {!isWide && (
        <MobileAttentionStack
          selectedKey={selectedTarget?.key ?? null}
          onSelectRow={handleSelectRow}
          onSummary={setTodoSummary}
          tz={todayTz}
          todos={wsTodos}
          todayModel={todayModel}
          calendarConnected={calendarConnected}
          digestState={digestState}
          awaySince={awaySince}
          awayDismissed={awayDismissed}
          onDismissAway={handleDismissAway}
          onOpenToday={handleOpenToday}
          onFirstAction={recordFirstAction}
        />
      )}
      {/* the conversation never scrolls sideways: wide code and tables scroll in their own box, and a pixel too wide here
       * put a horizontal scrollbar line under the messages on every swipe */}
      <div className="relative flex min-h-0 flex-1 flex-col"><div ref={scroller} tabIndex={-1} className="min-h-0 flex-1 overflow-y-auto overflow-x-hidden overscroll-none [overflow-anchor:none] outline-none" data-chat-scroll>
        <div className={cn("mx-auto flex w-full flex-col px-4 pb-10 pt-5 sm:px-6", CHAT_COLUMN_MAX_W)} style={{ gap: `${CHAT_ROW_GAP_PX}px` }} data-chat-messages>
          {list.length > 0 && <div ref={top} className="-mb-5 flex min-h-5 justify-center type-footnote text-tertiary" data-chat-older={loading ? "loading" : more ? "more" : ended ? "start" : "none"}>
            {loading ? <span className="flex items-center gap-2"><Spinner className="size-3.5" />{t("pages:chat.loadingOlder")}</span> : more ? <button type="button" className="hover:text-foreground" onClick={() => void loadOlder()}>{t("pages:chat.older")}</button> : ended && <span>{t("pages:chat.start")}</span>}
          </div>}
          {entries.length > 0 && <ReadingPosition rows={entries}
            capture={() => !stuck.current && !restoring.current ? preserving.current ?? anchorNow() : null}
            restore={preserveAnchor}>
            <VirtualList rows={entries} scroll={scroller} handle={virtual} estimate={estimateMessage} gap={CHAT_ROW_GAP_PX} startAtEnd={stuck.current} onScrollWrite={recordAutoScroll} render={({ m, index }) => {
            const before = entries[index - 1]?.m
            const at = m.created
            const day = !!at && (!before?.created || new Date(before.created).toDateString() !== new Date(at).toDateString())
            const id = m.id
            return <MessageRow id={id} previous={before} day={day} last={id === (m.k === "me" ? lastMe : lastSteve)} flashing={id === flash} memory={processMemory} onOpenNotices={handleOpenNotices} onOpenNoticeItem={handleOpenNoticeItem} />
          }} /></ReadingPosition>}
          <LiveTail memory={processMemory} />
          {!list.length && st.ready && st.onboard < 0 && <div className="flex flex-col items-center gap-3 px-6 pt-4 text-center lg:pt-[18vh] anim-in" data-chat-empty>
            <ActorAvatar actorId="steve" size={48} tooltip={false} />
            <div className="type-title">{t("pages:chat.emptyHead", { name: S?.n ?? "Steve" })}</div>
            <p className="max-w-[460px] text-balance type-callout text-muted-foreground">{t("pages:chat.emptyBody", { name: S?.n ?? "Steve" })}</p>
          </div>}
          {st.onboard >= 0 && <Suspense fallback={null}><Onboarding /></Suspense>}
        </div>
      </div>
      {/* pinned to the list, not the page: the composer's height differs between phone and desktop and grows with the queue */}
      {back ? <div className="absolute bottom-3 left-1/2 flex -translate-x-1/2 items-center gap-0.5 rounded-full bg-popover p-1 shadow-lg anim-in" data-jump-bar>
          {back !== "latest" && <Button size="sm" variant="ghost" className="rounded-full" onClick={() => { setBack(null); preserveAnchor(back); if (latest() > leftAt.current) setUnread(true) }} data-jump-back><Undo2Icon />{t("pages:chat.jumpBack")}</Button>}
          <Button size="sm" variant="ghost" className="rounded-full text-muted-foreground" onClick={bottom} data-jump-latest>{fresh ? t("pages:chat.newCount", { count: fresh }) : t("pages:chat.latest")}<ArrowDownIcon /></Button>
        </div>
        : unread && <Button className="absolute bottom-3 left-1/2 -translate-x-1/2 rounded-full shadow-lg anim-in" size="sm" onClick={bottom} data-new-messages>{fresh ? t("pages:chat.newCount", { count: fresh }) : t("pages:chat.newMessages")}<ArrowDownIcon /></Button>}</div>
      <div className={cn("mx-auto w-full shrink-0 px-4 pb-[76px] pt-3 sm:px-6 md:pb-5", CHAT_COLUMN_MAX_W)} data-chat-input>
        <ComposerDecisions skip={inThread} focus={focusItem()} threadItems={threadCardItems()} />
        <ComposerBars />
        <div className="flex min-w-0 justify-start px-1" data-chat-model><SteveModelControl /></div>
        <ChatComposer draftKey={draftKey(st.workspace?.id, "chat")} handle={composer} queue={<ChatQueue composer={composer} />} placeholder={focusItem() ? t("pages:chat.placeholderFocus", { item: focusItem() }) : chatBusy() ? t("pages:chat.placeholderBusy", { name: S?.n ?? "Steve" }) : t("pages:chat.placeholder", { name: S?.n ?? "Steve" })} testId="chat" onSend={(t, files, refs, mentions, clientId, _how, itemRefs) => { recordFirstAction(); bottom(); return chatSend(t, files, refs, mentions, clientId, itemRefs) }} onStop={stopReply}
          onCommand={(c) => { recordFirstAction(); if (c === "digest") { void chatSend("/汇报"); return } openSheet(c) }} />
      </div>
    </div><HistoryPanel /><ChatRightRail selectedTarget={selectedTarget} onSelectTab={handleSelectTab} onClearTarget={clearSelectedTarget} onOpenItem={handleOpenNoticeItem} tz={todayTz} todayModel={todayModel} calendarConnected={calendarConnected} expandedUpcoming={expandedUpcoming} onToggleExpandUpcoming={() => setExpandedUpcoming((v) => !v)} onFirstAction={recordFirstAction} /></div>
  )
})

/** the day line in the conversation: 今天, 昨天, then the date */
const chatDay = (ts: number) => dayLabel(ts)

function Day({ at }: { at?: number }) {
  return at ? <div className="mb-6 flex items-center gap-4 type-label text-tertiary" data-chat-day><span className="h-px flex-1 bg-border/70" /><span>{chatDay(at)}</span><span className="h-px flex-1 bg-border/70" /></div> : null
}

function ChatComposer(props: ComponentProps<typeof Composer>) {
  const busy = useChatLive((s) => s.thinking || !!s.live)
  return <Composer {...props} busy={busy} />
}

const LiveTail = memo(function LiveTail({ memory }: { memory: ProcessMemory }) {
  const t = useT()
  const mid = useChatLive((s) => s.draft?.mid)
  const working = useChatLive((s) => !!(s.draft || s.live || s.thinking))
  const sending = useChatLive((s) => s.sending)
  const steveName = st.bots.steve?.n ?? "Steve"
  if (!working && !sending.some((m) => !m.held)) return null
  return <div className="flex flex-col gap-2" data-chat-draft={mid} aria-busy="true">
    {sending.filter((m) => !m.held).map((m) => (
      <div key={m.clientId} role="article" aria-label={t("pages:chat.msgBy", { author: t("thread:who.me") })} className="flex flex-col">
        <Me t={m.t ?? ""} files={m.files} refs={m.refs} />
      </div>
    ))}
    {working && (
      <div role="article" aria-label={t("pages:chat.msgBy", { author: steveName })} className="flex min-w-0 flex-col gap-2">
        {mid && <LiveReply key={mid} mid={mid} />}
        <LiveSteps memory={memory} />
      </div>
    )}
  </div>
})

function LiveReply({ mid }: { mid: string }) {
  const [text, setText] = useState("")
  useEffect(() => {
    let shown = ""
    const publish = () => {
      const draft = presentedChatLive().draft
      if (draft?.mid !== mid || draft.text === shown) return
      // An external-store update must render synchronously; this local state
      // update can yield if input arrives while the markdown is reconciling.
      shown = draft.text
      startTransition(() => setText(draft.text))
    }
    const unsubscribe = observeChatLive(publish)
    publish()
    return unsubscribe
  }, [mid])
  return text ? <SteveSays still><Markdown text={text} streaming /></SteveSays> : null
}

const MessageRow = memo(function MessageRow({ id, previous, day, last, flashing, memory, onOpenNotices, onOpenNoticeItem }: {
  id?: string; previous?: Msg; day: boolean; last: boolean; flashing: boolean; memory: ProcessMemory; onOpenNotices: (noticeRef?: string) => void; onOpenNoticeItem: (itemId: string) => void
}) {
  const m = useThreadMessage(id)
  const drafted = useChatLive((s) => !!id && s.drafted === id)
  const t = useT()
  if (!m) return null
  const dayLabel = <Day at={day ? m.created : undefined} />

  /* the jumped-to message: a wash with a soft halo, both fading in and out together; the radius stays when it fades */
  const lit = m.id && flashing ? "bg-blue/8 shadow-[0_0_0_8px_color-mix(in_srgb,var(--blue)_8%,transparent)]" : ""
  /* a quote of the message right above says nothing the eye does not already see */
  const replyTo = m.replyTo && m.replyTo !== previous?.id ? m.replyTo : undefined
  /* an item's report is the card's delivery, folded there; not a second, full copy above it */
  const delivered = !!m.card && !m.cardOnly && !!m.t && m.card.delivery?.text === m.t
  const steveName = st.bots.steve?.n ?? "Steve"
  if (m.k === "me") {
    return <>
      {dayLabel}
      <div tabIndex={-1}
        role="article"
        aria-label={t("pages:chat.msgBy", { author: t("thread:who.me") })}
        className={cn("group/me relative flex flex-col gap-1.5 rounded-xl outline-none transition-[background-color,box-shadow] duration-260 ease-(--ease-out)", lit)}
        data-msg={id} data-flash={lit ? "" : undefined}>
        <QuoteHead id={replyTo} className="self-end" />
        {m.a2uiAction ? <A2uiActionNote a={m.a2uiAction} /> : <Me t={m.t ?? ""} files={m.files} refs={m.refs} />}
        <QueuedNote m={m} />
        <MeActions m={m} last={last} />
      </div>
    </>
  }
  if (m.notice) return <>{dayLabel}<NoticeLine m={m} onOpen={onOpenNotices} onOpenItem={onOpenNoticeItem} /></>
  return <>
    {dayLabel}
    <div tabIndex={-1}
      role="article"
      aria-label={t("pages:chat.msgBy", { author: steveName })}
      className={cn("group/sm relative flex min-w-0 flex-col gap-2.5 rounded-xl outline-none transition-[background-color,box-shadow] duration-260 ease-(--ease-out)", lit)}
      data-msg={id} data-attention-reply={m.k === "steve" && !drafted ? id : undefined} data-flash={lit ? "" : undefined}>
      <QuoteHead id={replyTo} itemId={m.card?.item ?? m.item} />
      <TurnInterruption m={m} />
      <SteveSays still={drafted}>
        {!m.update && !m.cardOnly && !delivered && <A2uiHost msg={id} records={m.a2ui}>
          <Markdown text={linkCites(m.t ?? "", m.cites)} replyFiles />
        </A2uiHost>}
        {m.item && !m.update && !m.card && (m.wasCard || threadCardItems().has(m.item)
          ? <CardLink id={m.item} from={id} /> : <ItemRef id={m.item} />)}
        {m.card ? <ItemCard c={m.card} /> : <Updates m={m} />}
        <OfferLine m={m} /><CycleReopenCards m={m} /><CancelledRouteCards m={m} /><SupplementSummaries m={m} /><AskChips m={m} /><Rerun m={m} />
      </SteveSays>
      {m.meet && meeting() && id === st.settings.onboardFrom && <Button size="sm" variant="ghost"
        className="-mt-1 self-start text-muted-foreground" onClick={() => void endMeeting()} data-meet-skip>{t("pages:chat.onboard.meetSkip")}</Button>}
      {m.cfgs && <div className="-mt-1 flex flex-col gap-2 self-start">{m.cfgs.map((p) => <ProposalCard key={p.id} p={p} inChat />)}</div>}
      <Cites cites={m.cites} />
      <StepsBlock m={m} memory={memory} />
      <MsgActions m={m} last={last} />
    </div>
  </>
})

const cardSets = new WeakMap<ReturnType<typeof messageViews>, Set<string>>()
function threadCardItems() {
  const views = messageViews()
  let cards = cardSets.get(views)
  if (!cards) {
    cards = new Set(views.flatMap(({ id }) => {
      const item = threadMsg(id)?.card?.item
      return item ? [item] : []
    }))
    cardSets.set(views, cards)
  }
  return cards
}
