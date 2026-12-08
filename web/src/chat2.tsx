import { notices, useShellSelector, useShellStore, useNotices } from "@/store"
import { useChatLive, useSpaceLive } from "@/data/live"
import { getItem } from "@/store"
import { useWorkSummary } from "@/running-pill"
/* Chat page, second pass (ST-6): what Steve did for each message, folded like an agent transcript; notifications in
 * Today right rail (and sheet on narrow screens); failures also leave one short line in the conversation.
 * Also: the open cards a session waits on, shown inside the session page. */
import { useEffect, useLayoutEffect, useMemo, useReducer, useRef, useState, type ReactNode } from "react"
import { cn } from "cn"
import { ArchiveIcon, ChevronDownIcon, CircleAlertIcon, CircleCheckIcon, InfoIcon, ListPlusIcon, MegaphoneIcon, PanelRightIcon, SendIcon, SlidersHorizontalIcon, SquareIcon, XIcon } from "lucide-react"
import { Collapsible, CollapsibleContent } from "@/components/ui/collapsible"
import { type TrailItem } from "@/components/work-trail"
import { SILENCE_HINT_THRESHOLD_S, recoveredCalls } from "@/thread/chat-progress"
import type { ThreadResearchStage } from "@/gen"
import { toolClass } from "@/thread/tools"
import { steveToolIcon } from "@/tool-icons"
import { Button } from "@/components/ui/button"
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip"
import { st, tm, botName, projectName, tagName, unreadNotices, readNotices, dismissNotice, type Msg, type Steps } from "@/store"
import { ChatThinking } from "@/thread/thinking"
import { go, SectionLabel } from "@/ui"
import type { RNotice } from "@/api"
import { PinnedPlan, ResearchSubtasks, liveCountsSummary, researchLiveItems, researchSummary, researchStep } from "@/thread/parts"
import { NOTICE_READ_DWELL_MS } from "@/notify-cursor"
import { t, useT } from "@/i18n"
import { reducedMotion } from "@/lib/motion"

/* ───────── what Steve did ───────── */
/* labels are functions so they follow a language change */
const KIND: Record<string, () => string> = { chat: () => t("shell:chat.kind.answer"), answer: () => t("shell:chat.kind.answer"), research: () => t("shell:chat.kind.research"), item: () => t("shell:chat.kind.item"), ask: () => t("shell:chat.kind.ask"), supplement: () => t("shell:chat.kind.supplement"), status: () => t("shell:chat.kind.status"), config: () => t("shell:chat.kind.config"), reroute: () => t("shell:chat.kind.reroute") }
const kindLabel = (k: string) => KIND[k]?.() ?? k
const TOOL: Record<string, [() => string, any]> = { create_item: [() => t("shell:chat.tool.createItem"), ListPlusIcon], draft_config: [() => t("shell:chat.tool.draftConfig"), SlidersHorizontalIcon], supplement: [() => t("shell:chat.tool.supplement"), SendIcon], digest: [() => t("shell:chat.tool.digest"), MegaphoneIcon] }
/* a tenth of a second only matters under ten */
const secs = (ms?: number) => (ms == null ? "" : ms < 1000 ? t("shell:chat.ms", { n: ms }) : t("common:time.secondsN", { n: ms < 10_000 ? (ms / 1000).toFixed(1) : Math.round(ms / 1000) }))
/* the folded line's gist, unless the reply itself starts by saying it */
const firstSentence = (t: string) => t.split(/(?<=[。！？.!?])\s*/)[0]?.slice(0, 80) ?? ""
const RESEARCH_ERROR: Record<string, () => string> = {
  permission_denied: () => t("shell:chat.researchError.permissionDenied"),
  invalid_arguments: () => t("shell:chat.researchError.invalidArguments"),
  transport: () => t("shell:chat.researchError.transport"),
  guard_violation: () => t("shell:chat.researchError.guardViolation"),
  unknown: () => t("shell:chat.researchError.unknown"),
}
const researchError = (code?: string) => (code && Object.hasOwn(RESEARCH_ERROR, code) ? RESEARCH_ERROR[code] : RESEARCH_ERROR.unknown)()
/** one line for the folded block and the rail */
export function stepsSummary(s: Steps): string {
  const r = s.route
  if (s.research) return researchSummary(s)
  if (s.answer?.thought) return firstSentence(s.answer.thought)
  if (r?.why) return r.why
  if (r) { const who = r.kind === "item" ? botName(r.picked ?? r.bot ?? null) : ""; return who ? `${kindLabel(r.kind)} · ${who}` : kindLabel(r.kind) }
  const tool = s.tools?.[0]; return tool ? TOOL[tool.name]?.[0]() ?? tool.name : ""
}
const OPEN_EV = "steve-open-steps"
/** scroll the conversation to a message's steps and unfold them */
export function openSteps(id: string) { window.dispatchEvent(new CustomEvent(OPEN_EV, { detail: id })) }

/** Kept by the conversation page, not shared between workspaces. The research run ID is stable
 * across streaming and persistence; a direct draft is paired only with the reply that replaced it. */
export type ProcessMemory = Map<string, { open: boolean; top: number }>
const draftKeyOf = (mid: string, start: number) => `draft:${mid}:${start}`
function useProcess(memory: ProcessMemory, key: string, from?: string) {
  const [, draw] = useReducer((n: number) => n + 1, 0)
  const saved = memory.get(key) ?? (from ? memory.get(from) : undefined)
  useLayoutEffect(() => {
    if (saved && !memory.has(key)) { memory.set(key, saved); if (from) memory.delete(from) }
  }, [key, from, memory, saved])
  return {
    open: saved?.open ?? false, scrollPosition: saved,
    onOpenChange: (open: boolean) => {
      const next = saved ?? { open, top: 0 }; next.open = open
      memory.set(key, next); draw()
    },
  }
}
type End = "failed" | "user" | "budget" | "violation" | "restart"
const outcome = (m: Msg): End | undefined => m.steps?.research?.stopped ?? (m.stopped ? "user" : m.steps?.answer?.failed ? "failed" : m.rerun ? "restart" : undefined)
export function TurnInterruption({ m }: { m: Msg }) {
  const t = useT(), end = outcome(m)
  if (!end) return null
  const detail = end === "budget" || end === "violation" || end === "restart" ? t(`thread:progress.${end}`) : undefined
  return <div className={cn("flex items-start gap-2 rounded-lg border bg-muted/35 px-3 py-2 type-callout", end === "user" ? "text-muted-foreground" : "text-destructive")} data-chat-interruption={end}>
    <CircleAlertIcon className="mt-0.5 size-4 shrink-0" aria-hidden />
    <div><p className="font-medium">{t(end === "user" ? "thread:progress.stopped" : "thread:progress.unfinished")}</p>{detail && <p className="text-foreground">{detail}</p>}</div>
  </div>
}

export function StepsBlock({ m, memory }: { m: Msg; memory: ProcessMemory }) {
  const s = m.steps ?? (m.stopped ? { tools: [] } : undefined), t = useT()
  const end = outcome(m)
  const from = useChatLive((live) => m.id === live.drafted && m.origin && live.draftedStart != null ? draftKeyOf(m.origin, live.draftedStart) : undefined)
  const process = useProcess(memory, s?.research?.run ? "run:" + s.research.run : "msg:" + m.id, from)
  const openFromRail = useRef(process.onOpenChange); openFromRail.current = process.onOpenChange
  useEffect(() => {
    const h = (e: Event) => {
      if ((e as CustomEvent).detail !== m.id) return
      openFromRail.current(true)
      const el = document.getElementById("steps-" + m.id), scroller = el?.closest<HTMLElement>("[data-chat-scroll]")
      if (el && scroller) scroller.scrollTo({ top: scroller.scrollTop + el.getBoundingClientRect().top - scroller.getBoundingClientRect().top - 24, behavior: reducedMotion() ? "auto" : "smooth" })
    }
    window.addEventListener(OPEN_EV, h); return () => window.removeEventListener(OPEN_EV, h)
  }, [m.id, openFromRail])
  const tools = s?.tools ?? []
  if (!s || (!s.route && !tools.length && !s.answer && !s.research && !s.plan?.length && !s.thoughts?.length && !s.subtasks?.length && !m.stopped)) return null
  const r = s.route
  const routeDesc = r && [kindLabel(r.kind), r.kind === "item" && botName(r.picked ?? r.bot ?? null), r.project && projectName(r.project), ...(r.tags ?? []).map(tagName), ...(r.newTags ?? []).map((tag) => t("shell:chat.newTag", { tag }))].filter(Boolean).join(" · ")
  const items: TrailItem[] = []
  if (r) items.push({ t: "line", key: "route", state: "done", label: <span className="shrink-0">{t("shell:chat.triage")}</span>, detail: <span className="min-w-0 truncate text-foreground/85">{routeDesc}</span>, attrs: { "step-route": "" },
    body: <div className="pb-1 type-callout text-muted-foreground">{r.picked ? t("shell:chat.picked", { bot: botName(r.picked) }) : ""}{r.why}{r.guard && r.modelKind && r.modelKind !== r.kind ? t("shell:chat.guarded", { model: kindLabel(r.modelKind), kind: kindLabel(r.kind) }) : ""}<span className="ml-1.5 type-footnote tabular-nums text-tertiary">{[r.model, secs(r.ms)].filter(Boolean).join(" · ")}</span></div> })
  if (s.answer?.thought) items.push({ t: "think", key: "thought", text: s.answer.thought, live: false, ms: s.answer.ms, attrs: { "step-thought": "" } })
  for (const th of s.thoughts ?? []) {
    items.push({
      t: "think",
      key: "th:" + th.id,
      text: th.text,
      live: false,
      startedAt: th.started_at,
      at: th.at,
      ms: th.at != null ? Math.max(0, th.at - th.started_at) : undefined,
      attrs: { "step-thought": th.id },
    })
  }
  const recovered = recoveredCalls(tools, step => step.status === "ok")
  tools.forEach((tool, n) => {
    const brief = typeof tool.args?.brief === "string" ? tool.args.brief : undefined
    const desc = typeof tool.description === "string" && tool.description.trim() ? tool.description : brief
    const excerpt = typeof tool.excerpt === "string" && tool.excerpt.trim() ? tool.excerpt : undefined
    const known = TOOL[tool.name], item = tool.result?.item as string | undefined, state = tool.status === "failed" ? "fail" : "done"
    const err = (tool.error || (s.research && tool.status === "failed")) ? <div className="pb-1 type-callout text-destructive">{s.research ? researchError(tool.error) : tool.error}</div> : undefined
    const extra = tool.ms > 0 ? <span className="shrink-0 tabular-nums text-tertiary">{secs(tool.ms)}</span> : undefined
    if (!known && (desc !== undefined || steveToolIcon(tool.name))) {
      const row = researchStep(String(n), tool.name, tool.kind, desc ?? "", state)
      items.push({ ...row, card: { name: row.verb[1], args: brief || undefined, result: excerpt ?? tool.result, error: state === "fail" ? (s.research ? researchError(tool.error) : tool.error) : undefined, ms: tool.ms },
        attrs: { kind: toolClass(tool.name, tool.kind), "step-tool": tool.name, recovered: recovered.has(n) ? "" : undefined } })
      return
    }
    const detail = tool.name === "create_item" ? [item, botName((tool.result?.bot ?? tool.args.bot) as string), tool.result?.project ? projectName(tool.result.project as string) : t("shell:chat.noProject")].filter(Boolean).join(" · ")
      : tool.name === "draft_config" ? `${tool.result?.target ?? ""}${tool.result ? " · " + t("shell:chat.changes", { count: Number(tool.result.changes) }) : ""}` : tool.name === "supplement" ? String(tool.args.item ?? "") : ""
    const label = known ? known[0]() : tool.name
    items.push({ t: "line", key: String(n), state, attrs: { "step-tool": tool.name }, body: err,
      label: <span className={cn("shrink-0", state === "fail" && "text-destructive")}>{label}</span>,
      detail: <>{detail && (item ? <button type="button" className="min-w-0 truncate text-foreground/85 hover:text-foreground hover:underline" onClick={(e) => { e.stopPropagation(); go("#/items/" + item) }}>{detail}</button> : <span className="min-w-0 truncate text-foreground/85">{detail}</span>)}{extra}</> })
  })
  if (s.subtasks?.length) {
    items.push({
      t: "block",
      key: "subtasks",
      state: "done",
      body: <ResearchSubtasks subtasks={s.subtasks} live={false} />,
      attrs: { "live-subtasks": "" },
    })
  }
  const took = s.ms ?? s.research?.ms
  const status = end === "failed" || end === "violation" ? "error" : end ? "stopped" : "done"
  return <div id={"steps-" + m.id} className="w-full min-w-0 self-start" data-steps={m.id} data-stopped={m.stopped || undefined}>
    <ChatThinking items={items} status={status} durationMs={took}
      summary={s.research ? researchSummary(s, false) : undefined}
      pinned={s.plan?.length ? <PinnedPlan entries={s.plan} /> : undefined}
      {...process}
      endLabel={end ? t(`thread:research.stopped.${end}`) : undefined} headerAttrs={{ "data-steps-toggle": "" }} />
  </div>
}

const maxDefined = (a?: number, b?: number) => (a == null ? b : b == null ? a : Math.max(a, b))

/** The summary uses reported categories, never the command, path, tool title or prompt text. */
const ACTIVE_KIND = {
  read: "read",
  search: "search",
  exec: "exec",
  edit: "edit",
  delete: "delete",
  move: "move",
  fetch: "fetch",
  think: "think",
  steve: "steve",
  other: "other",
} as const
const PHASE_KEY = {
  start: "start",
  route: "route",
  triage: "route",
  research: "research",
  answer: "answer",
  supplement: "supplement",
  config: "config",
  item: "item",
} as const
function LiveStepsView({ l, mid, t0, thinkingStartedAt, thinkingAt, thinkingStage, thought, reply, phase, rawPhase, memory, action }: {
  l: ReturnType<typeof useChatLive<import("@/thread/chat-progress").LiveRun | null>>
  mid?: string; t0?: number; thinkingStartedAt?: number; thinkingAt?: number; thinkingStage?: ThreadResearchStage
  thought?: string; reply: boolean; phase: string; rawPhase: string; memory: ProcessMemory; action?: ReactNode
}) {
  const t = useT()
  const down = useShellSelector(() => st.down)
  useShellSelector(() => st.bots.steve)
  const items = useMemo<TrailItem[]>(() => {
    const out = l ? researchLiveItems(l) : []
    if (thought && !l?.thoughts?.length) {
      out.unshift({ t: "think", key: "thought", text: thought, live: !reply, t0 })
    }
    return out
  }, [l, thought, reply, t0, t])
  const kind = down ? undefined : l?.now?.kind
  const actionKind = kind && Object.hasOwn(ACTIVE_KIND, kind) ? ACTIVE_KIND[kind as keyof typeof ACTIVE_KIND] : undefined
  const phaseKey = rawPhase && Object.hasOwn(PHASE_KEY, rawPhase)
    ? PHASE_KEY[rawPhase as keyof typeof PHASE_KEY]
    : undefined
  const label = down ? t("thread:progress.unavailable")
    : reply ? t("pages:chat.doing.reply")
    : actionKind ? t(`thread:progress.action.${actionKind}`)
    : l?.stage ? t(`thread:progress.stage.${l.stage}`)
    : thinkingStage === "thinking" || thinkingStage === "writing" ? t(`thread:progress.stage.${thinkingStage}`)
    : phaseKey ? t(`shell:chat.phase.${phaseKey}`)
    : thinkingStage ? t(`thread:progress.stage.${thinkingStage}`)
    : t("shell:chat.phase.start")
  const process = useProcess(memory, l ? "run:" + l.run : mid && t0 != null ? draftKeyOf(mid, t0) : "starting")
  const totalStartedAt = !down ? (l?.startedAt ?? thinkingStartedAt ?? t0) : undefined
  const lastActivity = !down ? maxDefined(l?.at, thinkingAt) : undefined
  const planEntries = l?.plan ?? []
  return <div className="flex w-full min-w-0 items-start gap-2 self-start" data-live-steps={phase} data-research-live={l?.run}>
    <div className="min-w-0 flex-1">
      <ChatThinking items={items} label={`${(st.bots.steve ? botName("steve") : "Steve")} · ${label}`}
        summary={l ? liveCountsSummary(l, t) : undefined}
        pinned={planEntries.length > 0 ? <PinnedPlan entries={planEntries} /> : undefined}
        startedAt={totalStartedAt} lastActivity={lastActivity} silenceThresholdSeconds={SILENCE_HINT_THRESHOLD_S}
        {...process} headerAttrs={{ "data-steps-toggle": "" }} />
    </div>
    {action}
  </div>
}

export function LiveSteps({ memory }: { memory: ProcessMemory }) {
  const l = useChatLive((s) => s.live)
  const mid = useChatLive((s) => s.draft?.mid)
  const t0 = useChatLive((s) => s.draft?.t0)
  const thinkingStartedAt = useChatLive((s) => s.thinkingStartedAt)
  const thinkingAt = useChatLive((s) => s.thinkingAt)
  const thinkingStage = useChatLive((s) => s.thinkingStage)
  const thought = useChatLive((s) => (l?.thoughts?.length ? "" : s.draft?.thought))
  const reply = useChatLive((s) => !!s.draft?.text)
  const phase = useChatLive((s) => s.draft?.text ? "reply" : s.live ? "research" : s.phase || "start")
  const rawPhase = useChatLive((s) => s.phase)
  return <LiveStepsView l={l} mid={mid} t0={t0} thinkingStartedAt={thinkingStartedAt} thinkingAt={thinkingAt}
    thinkingStage={thinkingStage} thought={thought} reply={reply} phase={phase} rawPhase={rawPhase} memory={memory} />
}

/** Real-time thinking / tool-call progress for an IM channel conversation (`chan:<space_id>`). */
export function SpaceLiveSteps({ space, memory, onStop, stopping }: {
  space: string; memory: ProcessMemory; onStop?: () => void; stopping?: boolean
}) {
  const t = useT()
  const active = useSpaceLive(space, (s) => s.thinking || !!s.live || !!s.draft)
  const l = useSpaceLive(space, (s) => s.live)
  const mid = useSpaceLive(space, (s) => s.draft?.mid)
  const t0 = useSpaceLive(space, (s) => s.draft?.t0)
  const thinkingStartedAt = useSpaceLive(space, (s) => s.thinkingStartedAt)
  const thinkingAt = useSpaceLive(space, (s) => s.thinkingAt)
  const thinkingStage = useSpaceLive(space, (s) => s.thinkingStage)
  const thought = useSpaceLive(space, (s) => (l?.thoughts?.length ? "" : s.draft?.thought))
  const draftText = useSpaceLive(space, (s) => s.draft?.text ?? "")
  const reply = !!draftText
  const phase = useSpaceLive(space, (s) => s.draft?.text ? "reply" : s.live ? "research" : s.phase || "start")
  const rawPhase = useSpaceLive(space, (s) => s.phase)
  if (!active) return null
  return <div className="mt-4 flex w-full min-w-0 flex-col gap-2" data-im-live-steps={space}>
    <LiveStepsView l={l} mid={mid} t0={t0} thinkingStartedAt={thinkingStartedAt} thinkingAt={thinkingAt}
      thinkingStage={thinkingStage} thought={thought} reply={reply} phase={phase} rawPhase={rawPhase} memory={memory}
      action={onStop ? <Button type="button" size="xs" variant="ghost" disabled={stopping} onClick={onStop} className="mt-0.5 shrink-0 gap-1 text-muted-foreground hover:text-destructive" data-im-live-stop>
        <SquareIcon className="size-3 fill-current" />
        <span>{t("channels:body.stopLive")}</span>
      </Button> : undefined} />
    {draftText && <div className="min-w-0 w-full whitespace-pre-wrap break-words type-chat text-foreground" data-im-live-draft>{draftText}</div>}
  </div>
}

/** a failure notification's line in the conversation; it leaves once closed by hand or by a later release of its item */
export function NoticeLine({
  m,
  onOpen,
  onOpenItem,
}: {
  m: Msg
  onOpen: (noticeRef?: string) => void
  onOpenItem?: (itemId: string) => void
}) {
  const t = useT()
  const refId = m.notice?.ref
  const openPrimary = () => {
    if (m.item) {
      if (onOpenItem) onOpenItem(m.item)
      else go("#/items/" + m.item)
      return
    }
    onOpen(refId)
  }
  return (
    <div className="flex max-w-[88%] items-start gap-2.5 self-start px-1 type-callout anim-in" data-notice-line={refId ?? m.id}>
      <CircleAlertIcon className="mt-0.5 size-4 shrink-0 text-destructive" strokeWidth={1.75} />
      <div className="min-w-0 flex-1 wrap-anywhere">
        <button
          type="button"
          onClick={openPrimary}
          className="block w-full rounded-xs text-left text-foreground hover:underline focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
          data-notice-trigger
        >
          {m.t}
        </button>
        <span className="mt-1 flex flex-wrap gap-x-3 type-footnote text-muted-foreground">
          {m.item && (
            <button
              type="button"
              className="hover:text-foreground hover:underline"
              onClick={() => (onOpenItem ? onOpenItem(m.item!) : go("#/items/" + m.item))}
              data-notice-item={m.item}
            >
              {t("shell:chat.goItem", { item: m.item })}
            </button>
          )}
          <button type="button" className="hover:text-foreground hover:underline" onClick={() => onOpen(refId)} data-notice-open>
            {t("shell:chat.allNotices")}
          </button>
        </span>
      </div>
      <Tooltip>
        <TooltipTrigger render={<Button variant="ghost" size="icon-xs" aria-label={t("shell:chat.dismissNotice")} className="-my-0.5 shrink-0 text-muted-foreground" onClick={() => dismissNotice(refId ?? m.id!)} data-notice-dismiss />}><XIcon /></TooltipTrigger>
        <TooltipContent>{t("shell:chat.dismissNoticeHint")}</TooltipContent>
      </Tooltip>
    </div>
  )
}

/* ───────── right rail ───────── */
const RAIL = "steve-chat-rail"
/** Duration (ms) a focused notice row/section stays highlighted after clicking a notice in conversation. */
const NOTICE_HIGHLIGHT_MS = 2_400
/** Maximum older read notices rendered per section expansion. */
const MAX_RENDERED_SEEN_NOTICES = 50
const SECTION_HIGHLIGHT = "__section__"
const railPref = () => { const v = localStorage.getItem(RAIL); return v ? v === "1" : window.innerWidth >= 1280 }
/* one panel beside the conversation at a time on wide screens: the Today/matter rail or the history (ST-50); opening
 * the history hides the rail without forgetting that you keep it open */
let railOpen = railPref(), sheetOpen = false, historyOpen = false, noticesOpenRequested = false
let focusNoticeId: string | null = null, focusNoticeSeq = 0
let consumedHighlightSeq = 0, consumedSectionScrollSeq = 0, consumedRowScrollSeq = 0
const listeners = new Set<() => void>()
const bump = () => listeners.forEach((f) => f())
const isXlNow = () => typeof window !== "undefined" && typeof window.matchMedia === "function" && window.matchMedia("(min-width: 1280px)").matches
let railOpenedWide = isXlNow()
if (typeof window !== "undefined" && typeof window.matchMedia === "function") {
  const xlMq = window.matchMedia("(min-width: 1280px)")
  xlMq.addEventListener("change", (e) => {
    if (e.matches) {
      railOpenedWide = true
    } else {
      if (railOpen && railOpenedWide) {
        railOpen = false
        noticesOpenRequested = false
        focusNoticeId = null
        bump()
      }
      railOpenedWide = false
    }
  })
}
export function useRail() {
  const [, f] = useState(0)
  useEffect(() => { const h = () => f((x) => x + 1); listeners.add(h); return () => { listeners.delete(h) } }, [])
  return { railOpen: railOpen && !(historyOpen && wide()), sheetOpen, historyOpen, noticesRequested: noticesOpenRequested, focusNoticeId, focusNoticeSeq }
}
export const wide = () => window.matchMedia("(min-width: 1024px)").matches
export function useWide() {
  const [isWide, setWide] = useState(wide)
  useEffect(() => { const q = window.matchMedia("(min-width: 1024px)"), h = () => setWide(q.matches); q.addEventListener("change", h); return () => q.removeEventListener("change", h) }, [])
  return isWide
}
/** desktop: show or hide the rail (remembered); narrow screens: open the sheet */
export function toggleRail() {
  if (wide()) { if (historyOpen) { historyOpen = false; railOpen = true } else railOpen = !railOpen; if (railOpen) railOpenedWide = isXlNow(); if (!railOpen) { noticesOpenRequested = false; focusNoticeId = null } localStorage.setItem(RAIL, railOpen ? "1" : "0") } else { sheetOpen = !sheetOpen; if (!sheetOpen) { noticesOpenRequested = false; focusNoticeId = null } }
  bump()
}
export function setRailSheetOpen(open: boolean) {
  sheetOpen = open
  if (!open) { noticesOpenRequested = false; focusNoticeId = null }
  bump()
}
export function clearNoticesRequest() {
  if (!noticesOpenRequested && !focusNoticeId) return
  noticesOpenRequested = false
  focusNoticeId = null
  bump()
}
export function openRail() {
  if (wide()) {
    historyOpen = false
    railOpen = true
    railOpenedWide = isXlNow()
    try {
      localStorage.setItem(RAIL, "1")
    } catch {
      /* ignore storage errors */
    }
  } else sheetOpen = true
  bump()
}
export function setHistory(open: boolean) { historyOpen = open; if (open && !wide()) sheetOpen = false; bump() }
export function showNotices(noticeId?: string) {
  noticesOpenRequested = true
  focusNoticeId = noticeId ?? null
  focusNoticeSeq += 1
  if (wide()) {
    historyOpen = false
    railOpen = true
  } else {
    sheetOpen = true
  }
  bump()
}

/* the same notice again (a disk that keeps filling, the same release failing): one line, the latest, with the others under it */
const family = (n: RNotice) => n.kind + ":" + n.text.split(/[\d(:,\uFF08\uFF1A\uFF0C]/)[0].trim()
function similar(xs: RNotice[]): [RNotice, RNotice[]][] {
  const out: [RNotice, RNotice[]][] = [], at = new Map<string, number>()
  for (const n of xs) { const k = family(n), i = at.get(k); if (i === undefined || !k.split(":")[1]) { at.set(k, out.length); out.push([n, []]) } else out[i][1].push(n) }
  return out
}
function Similar({ n, more, notice, forceOpen = false }: { n: RNotice; more: RNotice[]; notice: (n: RNotice) => ReactNode; forceOpen?: boolean }) {
  const t = useT(), [open, setOpen] = useState(forceOpen)
  useEffect(() => {
    if (forceOpen) setOpen(true)
  }, [forceOpen])
  return <>{notice(n)}{more.length > 0 && <Collapsible open={open} onOpenChange={setOpen}>
    <CollapsibleContent>{more.map(notice)}</CollapsibleContent>
    <button type="button" className="mb-1 ml-6 flex items-center gap-1 self-start type-footnote text-muted-foreground hover:text-foreground" onClick={() => setOpen(!open)} aria-expanded={open} data-notice-similar={more.length}>{open ? t("shell:chat.similarHide") : t("shell:chat.similarMore", { count: more.length })}<ChevronDownIcon className={cn("size-3.5 transition-transform duration-260 ease-(--ease-out)", open && "rotate-180")} /></button>
  </Collapsible>}</>
}

/** Icon-only right-rail toggle shared by Chat and IM pages; opens Today or the selected matter. */
export function RailToggle({ className }: { className?: string }) {
  const { railOpen: open } = useRail(), isWide = useWide(), t = useT()
  const label = t("pages:chatRight.railToggle")
  return (
    <Tooltip>
      <TooltipTrigger render={<Button variant="ghost" size="icon-sm" aria-label={label} aria-pressed={open && isWide} onClick={toggleRail} className={cn("text-muted-foreground aria-pressed:bg-muted aria-pressed:text-foreground", className)} data-rail-toggle />}><PanelRightIcon /></TooltipTrigger>
      <TooltipContent>{label}</TooltipContent>
    </Tooltip>
  )
}

function Line({ children, onClick, test, highlighted }: { children: ReactNode; onClick?: () => void; test?: string; highlighted?: boolean }) {
  return (
    <button
      type="button"
      onClick={onClick}
      className={cn(
        "-mx-2 flex min-h-9 w-[calc(100%+16px)] items-center gap-2.5 rounded-lg px-2 py-1.5 text-left transition-colors hover:bg-sidebar-accent anim-in",
        highlighted && "bg-blue/8 ring-1 ring-inset ring-blue/30",
      )}
      data-rail-row={test}
      data-notice-highlight={highlighted ? "true" : undefined}
    >
      {children}
    </button>
  )
}
const NI: Record<string, any> = { release: MegaphoneIcon, archive: ArchiveIcon, system: InfoIcon }

export function NoticesSection({ active = true, onOpenItem }: { active?: boolean; onOpenItem?: (itemId: string) => void } = {}) {
  useNotices(active)
  useShellStore()
  useWorkSummary()
  const { noticesRequested, focusNoticeId: requestedNoticeId, focusNoticeSeq } = useRail()
  const [older, setOlder] = useState(false), t = useT()
  const [highlightedId, setHighlightedId] = useState<string | null>(null)
  const sectionRef = useRef<HTMLElement>(null)
  const unread = unreadNotices()
  const waiting = (n: RNotice) => !!n.item_id && !!getItem(n.item_id)?.wait
  /* failures stay on top until they are read and their item no longer waits on you, or until they are closed */
  const rows = notices()
  const pinned = rows.filter((n) => n.level === "fail" && !n.closed && (n.created > st.noticeSeen || waiting(n)))
  const rest = rows.filter((n) => !pinned.includes(n)), fresh = rest.filter((n) => n.created > st.noticeSeen), seen = rest.filter((n) => n.created <= st.noticeSeen)
  /* read ones fold away once there is something new; with nothing new the latest few stay visible */
  const base = pinned.length || fresh.length ? 0 : 5
  const attemptedSeenRef = useRef(0)
  const latestUnreadAt = unread.reduce((max, n) => Math.max(max, n.created), 0)
  /* what is on screen counts as read after a short pause (long enough for new notices to be seen highlighted); guard against retry loops if readNotices fails and rolls back */
  useEffect(() => {
    if (!active) {
      attemptedSeenRef.current = 0
      return
    }
    if (!latestUnreadAt || latestUnreadAt <= attemptedSeenRef.current) return
    const h = setTimeout(() => {
      attemptedSeenRef.current = latestUnreadAt
      readNotices()
    }, NOTICE_READ_DWELL_MS)
    return () => clearTimeout(h)
  }, [active, latestUnreadAt])

  const hasRequestedRow = !!requestedNoticeId && (
    pinned.some((r) => r.id === requestedNoticeId)
    || fresh.some((r) => r.id === requestedNoticeId)
    || seen.slice(0, MAX_RENDERED_SEEN_NOTICES).some((r) => r.id === requestedNoticeId)
  )
  const requestedInOlder = !!requestedNoticeId && seen.slice(base, MAX_RENDERED_SEEN_NOTICES).some((r) => r.id === requestedNoticeId)
  useEffect(() => {
    if (!active || !noticesRequested) {
      setHighlightedId(null)
      return
    }
    if (focusNoticeSeq === 0) return
    if (hasRequestedRow && requestedNoticeId) {
      if (consumedHighlightSeq !== focusNoticeSeq) {
        consumedHighlightSeq = focusNoticeSeq
        if (requestedInOlder) setOlder(true)
        setHighlightedId(requestedNoticeId)
      }
    } else if (consumedSectionScrollSeq !== focusNoticeSeq) {
      setHighlightedId(SECTION_HIGHLIGHT)
    }
  }, [active, noticesRequested, focusNoticeSeq, hasRequestedRow, requestedNoticeId, requestedInOlder])

  useEffect(() => {
    if (!active || !noticesRequested || focusNoticeSeq === 0) return
    const behavior = reducedMotion() ? "auto" : "smooth"
    let raf1 = 0
    let raf2 = 0
    const tryScrollRow = () => {
      if (!requestedNoticeId) return false
      const rowEl = sectionRef.current?.querySelector<HTMLElement>(`[data-rail-row="notice-${CSS.escape(requestedNoticeId)}"]`)
      if (!rowEl) return false
      consumedRowScrollSeq = focusNoticeSeq
      consumedSectionScrollSeq = focusNoticeSeq
      rowEl.scrollIntoView({ behavior, block: "nearest" })
      return true
    }
    if (hasRequestedRow && requestedNoticeId) {
      if (consumedRowScrollSeq === focusNoticeSeq) return
      raf1 = requestAnimationFrame(() => {
        if (tryScrollRow()) return
        raf2 = requestAnimationFrame(() => {
          if (tryScrollRow()) return
          if (consumedSectionScrollSeq !== focusNoticeSeq) {
            consumedSectionScrollSeq = focusNoticeSeq
            sectionRef.current?.scrollIntoView({ behavior, block: "start" })
          }
        })
      })
    } else if (consumedSectionScrollSeq !== focusNoticeSeq) {
      raf1 = requestAnimationFrame(() => {
        consumedSectionScrollSeq = focusNoticeSeq
        sectionRef.current?.scrollIntoView({ behavior, block: "start" })
      })
    }
    return () => {
      if (raf1) cancelAnimationFrame(raf1)
      if (raf2) cancelAnimationFrame(raf2)
    }
  }, [active, noticesRequested, focusNoticeSeq, hasRequestedRow, requestedNoticeId, older, highlightedId, rows.length])

  useEffect(() => {
    if (!active || !highlightedId) return
    const timer = setTimeout(() => setHighlightedId(null), NOTICE_HIGHLIGHT_MS)
    return () => clearTimeout(timer)
  }, [active, focusNoticeSeq, highlightedId])

  const notice = (n: RNotice) => {
    const I = n.level === "fail" ? CircleAlertIcon : n.level === "success" ? CircleCheckIcon : NI[n.kind] ?? InfoIcon, isNew = n.created > st.noticeSeen
    return (
      <Line
        key={n.id}
        onClick={() => (n.item_id ? (onOpenItem ? onOpenItem(n.item_id) : go("#/items/" + n.item_id)) : undefined)}
        test={"notice-" + n.id}
        highlighted={highlightedId === n.id}
      >
        <I className={cn("mt-0.5 size-4 shrink-0 self-start", n.level === "fail" && !n.closed ? "text-destructive" : n.level === "fail" ? "text-muted-foreground" : n.level === "success" ? "text-success" : "text-muted-foreground")} strokeWidth={1.75} />
        <span className="min-w-0 flex-1"><span title={n.text} className={cn("line-clamp-2 wrap-anywhere type-callout", isNew ? "font-medium text-foreground" : "text-foreground/80")}>{n.text}</span>
          <span className="mt-0.5 block type-footnote tabular-nums text-tertiary">{n.item_id && <span className="mr-1.5 font-mono">{n.item_id}</span>}{tm(n.created)}</span></span>
        {/* a new failure already stands out by its icon: the unread dot would only compete with it */}
        {isNew && <span className={cn("mt-1.5 size-2 shrink-0 self-start rounded-full bg-blue", n.level === "fail" && !n.closed && "sr-only")} aria-label={t("shell:chat.unread")} data-unread-dot />}
      </Line>
    )
  }
  const sectionHighlighted = highlightedId === SECTION_HIGHLIGHT
  return (
    <section
      ref={sectionRef}
      data-rail-notices
      data-notice-highlight={sectionHighlighted ? "true" : undefined}
      className={cn(sectionHighlighted && "rounded-lg bg-blue/8 ring-1 ring-inset ring-blue/30 p-2 -mx-2")}
    >
      <SectionLabel>{unread.length ? t("shell:chat.noticesUnread", { count: unread.length }) : t("shell:chat.notices")}</SectionLabel>
      {!rows.length && <div className="type-callout text-tertiary">{t("shell:chat.noticesEmpty")}</div>}
      {pinned.map(notice)}
      {similar(fresh).map(([n, more]) => (
        <Similar key={n.id} n={n} more={more} notice={notice} forceOpen={!!highlightedId && more.some((m) => m.id === highlightedId)} />
      ))}
      {similar(seen.slice(0, base)).map(([n, more]) => (
        <Similar key={n.id} n={n} more={more} notice={notice} forceOpen={!!highlightedId && more.some((m) => m.id === highlightedId)} />
      ))}
      {/* the read ones fold like the similar ones: the same chevron under the text, the height easing open */}
      {seen.length > base && <Collapsible open={older} onOpenChange={setOlder}>
        <CollapsibleContent>
          {similar(seen.slice(base, MAX_RENDERED_SEEN_NOTICES)).map(([n, more]) => (
            <Similar key={n.id} n={n} more={more} notice={notice} forceOpen={!!highlightedId && more.some((m) => m.id === highlightedId)} />
          ))}
        </CollapsibleContent>
        <button type="button" className="mt-1 ml-6 flex items-center gap-1 type-footnote text-muted-foreground hover:text-foreground" onClick={() => setOlder(!older)} aria-expanded={older} data-older>{older ? t("shell:chat.hideRead") : t("shell:chat.olderRead", { count: seen.length - base })}<ChevronDownIcon className={cn("size-3.5 transition-transform duration-260 ease-(--ease-out)", older && "rotate-180")} /></button>
      </Collapsible>}
    </section>
  )
}
