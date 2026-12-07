import {
  ArrowUpRightIcon,
  CheckCircle2Icon,
  ChevronDownIcon,
  ExternalLinkIcon,
  FileCodeIcon,
  FileTextIcon,
  GitBranchIcon,
  GitPullRequestIcon,
  MapPinIcon,
  XIcon,
} from "lucide-react"
import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type CSSProperties,
  type ReactNode,
} from "react"
import { cn } from "cn"
import {
  closedAnalysisReportDisplay,
} from "@/analysis-report"
import { calendarApi } from "@/api/calendar"
import { browserTz, dateForName, dayIn, hmIn, safeUrl, type Agenda } from "@/calendar/model"
import { HarnessMark } from "@/components/harness-mark"
import { AnalysisReportActions, AnalysisReportBadge, AnalysisReportUnreadableBadge } from "@/github/analysis-report-actions"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Sheet, SheetContent, SheetTitle } from "@/components/ui/sheet"
import { Spinner } from "@/components/ui/spinner"
import { renderUnifiedDiffLines } from "@/components/unified-diff"
import { SubSteps } from "@/components/work-trail"
import { formatSteveToolFallback } from "@/data/steve-tool-display"
import { useTranscripts } from "@/data/transcript"
import type { Transcript } from "@/data/transcript-model"
import { itemView, settled, useDecisionView, useOpenDecisions, useSettledVersion, useViewKinds } from "@/data/sync"
import type { ItemGitDiffFile, ItemGitResponse } from "@/gen"
import { lang, useT } from "@/i18n"
import { inboxDecisionHref } from "@/inbox-link"
import {
  aggregateSessionFiles,
  getSessionFilePatch,
} from "@/item-workbench/session-files"

type SessionFileSummary = ReturnType<typeof aggregateSessionFiles>[number]
import { DigestBatchCard, DigestRollupCard, inferredTodoBadgeLabel } from "@/digest/digest-rollup-card"
import { useItemGit, useItemGitDiff } from "@/item-workbench/state"
import { drop } from "@/todos/parts"
import { isEditableKeyboardTarget } from "@/lib/keyboard"
import { reducedMotion } from "@/lib/motion"
import {
  STEVE_TOOL,
  botName,
  decisionCard,
  getSession,
  itemDecisionCards,
  itemDisplayState,
  itemDisplayStatus,
  st,
  useHubEvents,
  useItemDetail,
  useShellSelector,
  useStore,
  useUserTimezone,
  type Item,
  type Rel,
  type Sess,
} from "@/store"
import { DecisionCard } from "@/thread/decision-card"
import { useMinute, useTodos } from "@/todos/data"
import type { Todo } from "@/todos/model"
import {
  Blank,
  PanelHead,
  SectionLabel,
  Segmented,
  SidePanel,
  Status,
  go,
  useScrollMore,
} from "@/ui"
import {
  NoticesSection,
  setRailSheetOpen,
  toggleRail,
  useRail,
} from "@/chat2"
import {
  ACTION_ROW_GAP_PX,
  ACTION_ROW_HEIGHT_PX,
  INITIAL_EAGER_DIFF_FILES,
  MAX_VISIBLE_ACTIONS,
  MIN_VISIBLE_ACTIONS,
  NOW_LABEL_COLLISION_MIN,
  TIMELINE_EVENT_COMPACT_HEIGHT_PX,
  TIMELINE_HOUR_HEIGHT_PX,
  buildTodayTimelineModel,
  computeVisibleActionCount,
  extractItemOrigin,
  extractRecentActions,
  normalizeItemTimeline,
  partitionItemOutputs,
  splitUnifiedDiffHunks,
  summarizeFoldedHunks,
  type ChatRightTab,
  type DiffHunk,
  type ItemPrSummary,
  type ItemReleaseBadge,
  type RecentAction,
  type SelectedChatTarget,
} from "./chat-right-model"
import { threadMessages } from "./history"

const RIGHT_RAIL_WIDTH_CLASS = "w-[clamp(340px,30vw,600px)]"
const ACTIONS_BOTTOM_RESERVE_PX = 28

function useMedia(query: string): boolean {
  const [matches, setMatches] = useState(() =>
    typeof window !== "undefined" ? window.matchMedia(query).matches : false,
  )
  useEffect(() => {
    const mq = window.matchMedia(query)
    const onChange = () => setMatches(mq.matches)
    onChange()
    mq.addEventListener("change", onChange)
    return () => mq.removeEventListener("change", onChange)
  }, [query])
  return matches
}

function verticalScrollMask(more?: string): CSSProperties | undefined {
  if (!more) return undefined
  if (more === "start end") {
    const mask =
      "linear-gradient(to bottom, transparent, black 20px, black calc(100% - 28px), transparent)"
    return { maskImage: mask, WebkitMaskImage: mask }
  }
  if (more === "start") {
    const mask = "linear-gradient(to bottom, transparent, black 20px, black)"
    return { maskImage: mask, WebkitMaskImage: mask }
  }
  const mask = "linear-gradient(to bottom, black calc(100% - 28px), transparent)"
  return { maskImage: mask, WebkitMaskImage: mask }
}

function detailHrefOf(target: SelectedChatTarget): string {
  if (target.itemId) return `#/items/${target.itemId}`
  if (target.entityKind === "item") return `#/items/${target.entityId}`
  if (target.entityKind === "todo") return `#/todos/${target.entityId}`
  if (target.sessionId) return `#/sessions/${target.sessionId}`
  if (target.entityKind === "session") return `#/sessions/${target.entityId}`
  if (target.entityKind === "decision") return inboxDecisionHref(target.entityId)
  return "#/inbox"
}

function useDecisionSettled(decisionId: string | null): boolean {
  const view = useDecisionView(decisionId)
  useSettledVersion()
  if (!decisionId) return false
  if (view !== undefined) return view.status !== "open"
  return settled().some((d) => d.id === decisionId && d.status !== "open")
}

function DecisionSettledBanner({ decisionId, className }: { decisionId: string; className?: string }) {
  const t = useT()
  return (
    <div
      role="status"
      data-chat-right-decision-settled={decisionId}
      className={cn(
        "flex min-w-0 flex-wrap items-center justify-between gap-2 rounded-lg border border-border/70 bg-muted/40 px-3 py-2 type-footnote text-muted-foreground",
        className,
      )}
    >
      <span className="inline-flex min-w-0 items-center gap-1.5 font-medium text-foreground">
        <CheckCircle2Icon className="size-3.5 shrink-0 text-success" aria-hidden />
        <span className="truncate">{t("pages:chatRight.decisionSettled")}</span>
      </span>
      <a
        href={inboxDecisionHref(decisionId)}
        className="shrink-0 text-muted-foreground transition-colors hover:text-foreground hover:underline"
      >
        {t("pages:chatRight.openInInbox")}
      </a>
    </div>
  )
}

function releaseBadgeTone(tone: Rel["tone"]) {
  if (tone === "ok") return "success" as const
  if (tone === "run") return "info" as const
  return "danger" as const
}

function DiffCounts({
  added,
  removed,
  showZero = true,
  className,
}: {
  added: number
  removed: number
  showZero?: boolean
  className?: string
}) {
  if (added <= 0 && removed <= 0) {
    return showZero ? (
      <span className={cn("font-mono tabular-nums text-muted-foreground", className)}>+0</span>
    ) : null
  }
  return (
    <span className={cn("font-mono tabular-nums", className)}>
      {added > 0 && <span className="text-success">+{added}</span>}
      {added > 0 && removed > 0 && " "}
      {removed > 0 && (
        <span className="text-destructive">
          {"\u2212"}
          {removed}
        </span>
      )}
    </span>
  )
}

function sessionStateLabel(t: ReturnType<typeof useT>, state: Sess["st"]): string {
  switch (state) {
    case "run":
      return t("pages:chatRight.sessionState.run")
    case "wait":
      return t("pages:chatRight.sessionState.wait")
    case "idle":
      return t("pages:chatRight.sessionState.idle")
    case "ended":
      return t("pages:chatRight.sessionState.ended")
  }
}

function CalendarRangeReader({
  from,
  to,
  userTz,
  onAgenda,
  onError,
}: {
  from: string
  to: string
  userTz: string
  onAgenda: (agenda: Agenda | null) => void
  onError: (err: string | null) => void
}) {
  const seqRef = useRef(0)
  const mountedRef = useRef(true)

  useEffect(() => {
    mountedRef.current = true
    return () => {
      mountedRef.current = false
    }
  }, [])

  const fetchRange = () => {
    const seq = ++seqRef.current
    calendarApi.events({ from, to }).then(
      (a) => {
        if (!mountedRef.current || seq !== seqRef.current) return
        onAgenda(a)
        onError(null)
      },
      (err) => {
        if (!mountedRef.current || seq !== seqRef.current) return
        onError((err as Error).message || "calendar error")
      },
    )
  }

  useEffect(() => {
    fetchRange()
  }, [from, to, userTz]) // eslint-disable-line react-hooks/exhaustive-deps

  useHubEvents(["calendar", "settings"], fetchRange, 400)
  return null
}

function WorkspaceTodosReader({ onTodos }: { onTodos: (todos: Todo[] | null) => void }) {
  const shared = useTodos()
  useEffect(() => {
    onTodos(shared.todos)
  }, [shared.todos, shared.ver, onTodos])
  return null
}

function ScrollPane({
  children,
  className,
  onScrollEl,
  testAttr,
}: {
  children: ReactNode
  className?: string
  onScrollEl?: (el: HTMLDivElement | null) => void
  testAttr: Record<string, string>
}) {
  const [scrollRef, scrollMore] = useScrollMore<HTMLDivElement>("y")

  useLayoutEffect(() => {
    onScrollEl?.(scrollRef.current)
    return () => onScrollEl?.(null)
  }, [onScrollEl, scrollRef])

  return (
    <div
      ref={scrollRef}
      style={verticalScrollMask(scrollMore)}
      data-more={scrollMore}
      className={cn(
        "relative min-h-0 flex-1 overflow-y-auto overflow-x-hidden overscroll-contain",
        className,
      )}
      {...testAttr}
    >
      {children}
    </div>
  )
}

function MatterRightHeader({
  target,
  detailItem,
  onSelectTab,
  onClearTarget,
  diffSummary,
}: {
  target: SelectedChatTarget
  detailItem?: Item | null
  onSelectTab: (tab: ChatRightTab) => void
  onClearTarget: () => void
  diffSummary?: { added: number; removed: number } | null
}) {
  const t = useT()
  const openDecs = useOpenDecisions()
  const isStandaloneDecision =
    target.entityKind === "decision" && !target.itemId && !target.sessionId
  const isSessionDetail =
    !target.itemId &&
    (target.entityKind === "session" || (target.entityKind === "decision" && Boolean(target.sessionId)))
  const decisionIdForHeader =
    target.entityKind === "decision"
      ? target.entityId
      : detailItem
        ? itemDecisionCards(detailItem, openDecs)[0]?.w.decision ?? null
        : null
  const decisionHref = decisionIdForHeader ? inboxDecisionHref(decisionIdForHeader) : null
  return (
    <div
      className="flex h-13 shrink-0 items-center gap-2 border-b border-sidebar-border px-4"
      data-chat-right-header
    >
      {isStandaloneDecision ? (
        <span className="min-w-0 truncate type-callout font-medium text-foreground">
          {t("pages:chatRight.decideMeta")}
        </span>
      ) : (
        <Segmented
          size="sm"
          value={target.tab}
          onChange={onSelectTab}
          label={t("pages:chatRight.tabListLabel")}
          options={[
            ["overview", t("pages:chatRight.tabs.overview")],
            ["changes", t("pages:chatRight.tabs.changes")],
          ]}
        />
      )}
      {!isStandaloneDecision && diffSummary && (diffSummary.added > 0 || diffSummary.removed > 0) && (
        <DiffCounts
          added={diffSummary.added}
          removed={diffSummary.removed}
          showZero={false}
          className="shrink-0 type-footnote"
        />
      )}
      <div className="ml-auto flex min-w-0 shrink items-center gap-1">
        {decisionHref && (
          <a
            href={decisionHref}
            data-chat-right-open-inbox
            aria-label={t("pages:chatRight.openInInboxLabel")}
            title={t("pages:chatRight.openInInboxLabel")}
            className="inline-flex min-w-0 items-center gap-1 rounded-md px-1.5 py-1 type-footnote text-muted-foreground transition-colors hover:bg-accent hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
          >
            <span className="truncate">
              {t(isStandaloneDecision ? "pages:chatRight.openInInboxLabel" : "pages:chatRight.openInInbox")}
            </span>
            <ArrowUpRightIcon className="size-3.5 shrink-0" aria-hidden />
          </a>
        )}
        {!isStandaloneDecision && (
          <Button
            variant="ghost"
            size="icon-sm"
            className="text-muted-foreground hover:text-foreground"
            aria-label={t(isSessionDetail ? "pages:chatRight.openSessionDetail" : "pages:chatRight.openDetail")}
            onClick={() => go(detailHrefOf(target))}
            data-chat-right-open-detail
          >
            <ArrowUpRightIcon />
          </Button>
        )}
        <Button
          variant="ghost"
          size="icon-sm"
          className="text-muted-foreground hover:text-foreground"
          aria-label={t("pages:chatRight.clearSelection")}
          onClick={onClearTarget}
          data-chat-right-clear
        >
          <XIcon />
        </Button>
      </div>
    </div>
  )
}

function PrRow({
  pr,
  release,
}: {
  pr: ItemPrSummary
  release?: ItemReleaseBadge | null
}) {
  const t = useT()
  return (
    <div
      className="flex min-w-0 items-center gap-2 rounded-md py-1"
      data-chat-right-pr={pr.id}
    >
      <GitPullRequestIcon className="size-3.5 shrink-0 text-blue" strokeWidth={1.75} aria-hidden />
      <span className="min-w-0 flex-1 truncate type-callout font-medium text-foreground">
        {pr.title}
      </span>
      {release && (
        <Badge tone={releaseBadgeTone(release.tone)} size="sm">
          {release.label}
        </Badge>
      )}
      {pr.url && (
        <Button
          variant="ghost"
          size="icon-sm"
          className="size-6 shrink-0 text-muted-foreground"
          aria-label={t("pages:chatRight.openPrLink", { title: pr.title })}
          onClick={() => {
            if (pr.url) window.open(pr.url, "_blank", "noopener,noreferrer")
          }}
        >
          <ExternalLinkIcon className="size-3.5" />
        </Button>
      )}
    </div>
  )
}

const KNOWN_TOOL_KINDS = new Set(["run", "edit", "read", "search", "fetch", "steve", "other"])

function actionVerbText(
  t: ReturnType<typeof useT>,
  a: RecentAction,
): string {
  if (a.source === "timeline") {
    switch (a.kind) {
      case "progress":
        return t("pages:chatRight.timelineVerb.progress")
      case "me":
        return t("pages:chatRight.timelineVerb.me")
      case "session":
        return t("pages:chatRight.timelineVerb.session")
      default:
        return t("pages:chatRight.timelineVerb.sys")
    }
  }
  if (a.kind === "steve") {
    const mapped = a.tool ? STEVE_TOOL[a.tool] : undefined
    if (mapped && mapped !== a.tool && mapped !== "Steve") return mapped
    if (a.verb) {
      const verbMapped = STEVE_TOOL[a.verb]
      if (verbMapped && verbMapped !== a.verb && verbMapped !== "Steve") return verbMapped
      if (a.verb !== "Steve" && a.verb !== "steve_tool_call") {
        if (a.tool && a.verb === a.tool) return formatSteveToolFallback(a.tool)
        return a.verb
      }
    }
    return a.tool ? formatSteveToolFallback(a.tool) : t("pages:chatRight.actionVerb.steve")
  }
  if (a.kind !== "other" && KNOWN_TOOL_KINDS.has(a.kind)) {
    return t(`pages:chatRight.actionVerb.${a.kind}` as "pages:chatRight.actionVerb.run")
  }
  return a.verb || t("pages:chatRight.actionVerb.other")
}

function RecentActionsSection({
  actions,
  scrollEl,
  resetKey,
  layoutKey,
}: {
  actions: RecentAction[]
  scrollEl: HTMLDivElement | null
  resetKey?: string
  layoutKey?: string
}) {
  const t = useT()
  const currentLang = lang()
  const listAnchorRef = useRef<HTMLDivElement>(null)
  const [expanded, setExpanded] = useState(false)
  const [visibleLimit, setVisibleLimit] = useState(() =>
    computeVisibleActionCount(0, actions.length),
  )

  useEffect(() => {
    setExpanded(false)
  }, [resetKey])

  useLayoutEffect(() => {
    const anchorEl = listAnchorRef.current
    if (!scrollEl || !anchorEl) return

    const measure = () => {
      const anchorOffsetTop =
        anchorEl.getBoundingClientRect().top -
        scrollEl.getBoundingClientRect().top +
        scrollEl.scrollTop
      const available =
        scrollEl.clientHeight - anchorOffsetTop - ACTIONS_BOTTOM_RESERVE_PX
      const next = computeVisibleActionCount(
        available,
        actions.length,
        ACTION_ROW_HEIGHT_PX,
        ACTION_ROW_GAP_PX,
        MIN_VISIBLE_ACTIONS,
        MAX_VISIBLE_ACTIONS,
      )
      setVisibleLimit(next)
    }

    measure()
    const ro = new ResizeObserver(measure)
    ro.observe(scrollEl)
    if (scrollEl.firstElementChild) ro.observe(scrollEl.firstElementChild)
    return () => ro.disconnect()
  }, [actions.length, scrollEl, layoutKey])

  const shown = expanded ? actions : actions.slice(0, visibleLimit)
  const canExpand = actions.length > visibleLimit
  const verbColClass = currentLang === "zh-CN" ? "min-w-11 max-w-28" : "min-w-16 max-w-36"

  return (
    <section className="min-w-0 py-3 last:pb-0" data-chat-right-section="actions">
      <SectionLabel
        right={
          canExpand ? (
            <button
              type="button"
              onClick={() => setExpanded((v) => !v)}
              className="rounded type-footnote text-muted-foreground transition-colors hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
              data-chat-right-actions-toggle
            >
              {expanded ? t("pages:chatRight.actionCollapse") : t("pages:chatRight.actionExpand")}
            </button>
          ) : undefined
        }
      >
        {t("pages:chatRight.section.recentActions")}
      </SectionLabel>
      <div
        ref={listAnchorRef}
        className="flex flex-col gap-1"
        data-chat-right-actions-count={shown.length}
        data-chat-right-actions-total={actions.length}
      >
        {actions.length === 0 ? (
          <Blank className="px-2 py-2 type-footnote">
            {t("pages:chatRight.noActions")}
          </Blank>
        ) : (
          shown.map((a) => (
            <div
              key={a.id}
              className="flex h-6 min-w-0 items-center gap-2 rounded-md px-1 type-footnote"
              data-chat-right-action-item={a.id}
            >
              <span
                className={cn(
                  "flex shrink-0 items-center gap-1 truncate font-medium",
                  verbColClass,
                  a.failed ? "text-destructive" : "text-muted-foreground",
                )}
              >
                {a.live && <Spinner className="size-3 shrink-0 text-blue" />}
                <span className="truncate">{actionVerbText(t, a)}</span>
              </span>
              {a.target && (
                <span
                  className="min-w-0 flex-1 truncate font-mono text-foreground/85"
                  title={a.target}
                >
                  {a.target}
                </span>
              )}
              {(a.added > 0 || a.removed > 0) && (
                <DiffCounts
                  added={a.added}
                  removed={a.removed}
                  showZero={false}
                  className="shrink-0"
                />
              )}
            </div>
          ))
        )}
      </div>
    </section>
  )
}

function ItemOverviewView({
  target,
  item,
  git,
  onSelectTab,
}: {
  target: SelectedChatTarget
  item: Item
  git: ItemGitResponse | null
  onSelectTab: (tab: ChatRightTab) => void
}) {
  const t = useT()
  useStore()
  const [scrollEl, setScrollEl] = useState<HTMLDivElement | null>(null)

  const sessionKey = item.ss.join(",")
  const sessionIds = useMemo(() => (sessionKey ? sessionKey.split(",") : []), [sessionKey])
  const latestSessionId = sessionIds.at(-1)
  const latestSession = latestSessionId ? getSession(latestSessionId) : undefined
  const loadIds = useMemo(() => (latestSessionId ? [latestSessionId] : []), [latestSessionId])
  const transcripts = useTranscripts(sessionIds, loadIds)
  const userTz = useUserTimezone()?.effective || browserTz()
  const branch = git?.branch ?? item.branch ?? null

  const projectName = useShellSelector(
    () => (item.project ? st.projects.find((p) => p.id === item.project)?.name ?? null : null),
  )
  const botRecord = item.b ? st.bots[item.b] : undefined
  const botLabel = botRecord?.n || (item.b ? botName(item.b) : null)
  const harness = botRecord?.h || botRecord?.harness || latestSession?.harness || latestSession?.h || null
  const modelName = latestSession?.m || botRecord?.model || botRecord?.m || null
  const planSteps = useMemo<[string, boolean][]>(() => {
    if (!item.plan?.length) return []
    return item.plan.map(([text, state]) => [text, state === 1])
  }, [item.plan])

  const timelineEntries = useMemo(() => normalizeItemTimeline(item.tl), [item.tl])
  const messages = threadMessages()
  const origin = useMemo(
    () =>
      extractItemOrigin({
        originMsgId: item.thread?.origin_msg,
        messages,
        serverOrigin: item.originView ?? null,
      }),
    [item.thread?.origin_msg, messages, item.originView],
  )

  const { prs, others: nonPrOutputs, release } = useMemo(
    () => partitionItemOutputs({ outs: item.outs, rel: item.rel }),
    [item.outs, item.rel],
  )

  const sessionFiles = useMemo(() => aggregateSessionFiles(sessionIds), [sessionIds, transcripts])
  const totalFiles = git?.status === "ready" ? git.total_files : sessionFiles.length
  const totalAdded =
    git?.status === "ready"
      ? git.total_added
      : sessionFiles.reduce((acc, f) => acc + f.added, 0)
  const totalRemoved =
    git?.status === "ready"
      ? git.total_removed
      : sessionFiles.reduce((acc, f) => acc + f.removed, 0)

  const evGroups = useMemo(
    () =>
      transcripts
        .filter((tr): tr is Transcript => !!tr)
        .map((tr) => tr.turns.flatMap((turn) => turn.ev)),
    [transcripts],
  )

  const recentActions = useMemo(
    () => extractRecentActions(evGroups, timelineEntries),
    [evGroups, timelineEntries],
  )

  const openDecs = useOpenDecisions()
  const preferredDecisionId = target.entityKind === "decision" ? target.entityId : null
  const decisionCards = itemDecisionCards(item, openDecs, preferredDecisionId)
  const targetedDecisionSettled = useDecisionSettled(preferredDecisionId)

  const metaParts = [item.id, projectName, botLabel, modelName].filter(Boolean)
  const originAuthor = origin?.author
    ? origin.author === "me"
      ? t("pages:chatRight.originYou")
      : origin.author === "steve"
        ? botName("steve") || "Steve"
        : origin.author
    : ""
  const originTime =
    origin?.created && origin.created > 0
      ? dayIn(origin.created, userTz) === dayIn(Date.now(), userTz)
        ? hmIn(origin.created, userTz)
        : `${dayIn(origin.created, userTz).slice(5)} ${hmIn(origin.created, userTz)}`
      : ""
  const originMeta = [originAuthor, originTime].filter(Boolean).join(" · ")

  const itemStateKind = itemDisplayState(item).kind
  const reportDisplay = closedAnalysisReportDisplay(itemStateKind, item.isAnalysisReport, item.analysisReport)
  const closedReport = reportDisplay?.kind === "report" ? reportDisplay.report : undefined
  return (
    <ScrollPane onScrollEl={setScrollEl} testAttr={{ "data-chat-right-panel": "overview" }}>
      <div className="flex min-w-0 flex-col divide-y divide-border/55 px-4 pb-5 pt-3.5">
        {/* Title & Status */}
        <div className="flex min-w-0 flex-col gap-1 pb-3" data-chat-right-summary>
          <div className="flex items-start justify-between gap-2">
            <div className="flex min-w-0 flex-1 items-start gap-2">
              {harness && <HarnessMark harness={harness} className="mt-1 size-4 shrink-0" />}
              <h2 className="min-w-0 flex-1 type-headline break-words text-foreground">
                {item.t}
              </h2>
            </div>
            {!reportDisplay && <Status s={itemDisplayStatus(item)} />}
          </div>
          {closedReport && (
            <div className="flex flex-wrap items-center gap-2 pt-0.5">
              <AnalysisReportBadge report={closedReport} pill />
            </div>
          )}
          {reportDisplay?.kind === "unreadable" && (
            <div className="flex flex-wrap items-center gap-2 pt-0.5">
              <AnalysisReportUnreadableBadge pill />
            </div>
          )}
          {metaParts.length > 0 && (
            <div className="flex flex-wrap items-center gap-1.5 type-footnote text-muted-foreground">
              {metaParts.map((part, idx) => (
                <span
                  key={`${idx}-${part}`}
                  className={idx === 0 ? "font-mono tabular-nums" : ""}
                >
                  {idx > 0 && <span className="mr-1.5 text-tertiary">·</span>}
                  {part}
                </span>
              ))}
            </div>
          )}
          {closedReport && (
            <AnalysisReportActions itemId={item.id} report={closedReport} compact />
          )}
          {decisionCards.length > 0 && (
            <div className="mt-2 flex min-w-0 flex-col gap-2.5" data-chat-right-decision>
              {decisionCards.map(({ i, w }) => (
                <DecisionCard key={w.decision} i={i} w={w} showItem={false} />
              ))}
            </div>
          )}
          {targetedDecisionSettled && preferredDecisionId && (
            <DecisionSettledBanner decisionId={preferredDecisionId} className="mt-2" />
          )}
        </div>

        {/* 1. 进度 */}
        <section className="min-w-0 py-3" data-chat-right-section="progress">
          <SectionLabel>{t("pages:chatRight.section.progress")}</SectionLabel>
          {planSteps.length > 0 ? (
            <SubSteps steps={planSteps} live={item.st === "run"} flat />
          ) : item.progress.trim() ? (
            <div className="py-0.5 type-callout text-foreground">
              {item.progress}
            </div>
          ) : !item.digestRollup && !item.digestBatch ? (
            <Blank className="px-2 py-2 type-footnote">
              {t("pages:chatRight.noProgress")}
            </Blank>
          ) : null}
          {item.digestRollup && (
            <div className="mt-2">
              <DigestRollupCard rollup={item.digestRollup} compact />
            </div>
          )}
          {item.digestBatch && (
            <div className="mt-2">
              <DigestBatchCard batch={item.digestBatch} compact />
            </div>
          )}
        </section>

        {/* 2. 起因 */}
        <section className="min-w-0 py-3" data-chat-right-section="origin">
          <SectionLabel>{t("pages:chatRight.section.origin")}</SectionLabel>
          {origin ? (
            <div className="type-callout break-words text-foreground/90">
              {originMeta && (
                <span
                  className="mr-1.5 type-footnote tabular-nums text-muted-foreground"
                  data-chat-right-origin-meta
                >
                  {originMeta}
                </span>
              )}
              {origin.label && (
                <Badge variant="secondary" size="sm" className="mr-1.5 align-baseline">
                  {origin.label}
                </Badge>
              )}
              {origin.href ? (
                <a href={origin.href} className="hover:underline" data-chat-right-origin-link>
                  {origin.text}
                </a>
              ) : (
                <span>{origin.text}</span>
              )}
            </div>
          ) : (
            <div className="type-footnote text-muted-foreground">
              {t("pages:chatRight.noOrigin")}
            </div>
          )}
        </section>

        {/* 3. 产出 */}
        <section className="min-w-0 py-3" data-chat-right-section="outputs">
          <SectionLabel>{t("pages:chatRight.section.outputs")}</SectionLabel>
          {!branch && prs.length === 0 && !release && totalFiles === 0 && nonPrOutputs.length === 0 && !item.digestRollup && !item.digestBatch ? (
            <Blank className="px-2 py-2 type-footnote">
              {t("pages:chatRight.noOutputs")}
            </Blank>
          ) : (
            <div className="flex flex-col gap-0.5">
              {item.digestRollup && !branch && prs.length === 0 && !release && totalFiles === 0 && nonPrOutputs.length === 0 && (
                <div className="flex flex-wrap items-center gap-x-2.5 gap-y-1 py-1 type-footnote text-muted-foreground" data-chat-right-digest-outputs>
                  <span>{t("views:digest.recordedTodos", { count: item.digestRollup.recorded.todos_count })}</span>
                  <span>·</span>
                  <span>{t("views:digest.recordedMemories", { count: item.digestRollup.recorded.memories_count })}</span>
                  <span>·</span>
                  <span>{t("views:digest.recordedSummaries", { count: item.digestRollup.recorded.summaries_count })}</span>
                </div>
              )}
              {item.digestBatch && !branch && prs.length === 0 && !release && totalFiles === 0 && nonPrOutputs.length === 0 && (
                <div className="flex flex-wrap items-center gap-x-2.5 gap-y-1 py-1 type-footnote text-muted-foreground" data-chat-right-digest-outputs>
                  <span>{t("views:digest.recordedTodos", { count: item.digestBatch.todos_count })}</span>
                  <span>·</span>
                  <span>{t("views:digest.recordedChanges", { count: item.digestBatch.changes_count })}</span>
                </div>
              )}
              {branch && (
                <div
                  className="flex min-w-0 items-center gap-2 py-1"
                  data-chat-right-branch
                >
                  <GitBranchIcon
                    className="size-3.5 shrink-0 text-muted-foreground"
                    strokeWidth={1.75}
                    aria-hidden
                  />
                  <span className="min-w-0 flex-1 truncate font-mono type-footnote font-medium text-foreground">
                    {branch}
                  </span>
                </div>
              )}
              {prs.map((prItem, idx) => (
                <PrRow
                  key={prItem.id}
                  pr={prItem}
                  release={prs.length === 1 && idx === 0 ? release : null}
                />
              ))}
              {release && prs.length !== 1 && (
                <div className="flex items-center py-1">
                  <Badge tone={releaseBadgeTone(release.tone)} size="sm">
                    {release.label}
                  </Badge>
                </div>
              )}
              {totalFiles > 0 && (
                <button
                  type="button"
                  onClick={() => onSelectTab("changes")}
                  data-chat-right-open-changes
                  className="flex w-full items-center gap-2 rounded-md px-1 py-1 text-left transition-colors hover:bg-accent/50 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
                >
                  <FileCodeIcon
                    className="size-3.5 shrink-0 text-muted-foreground"
                    strokeWidth={1.75}
                    aria-hidden
                  />
                  <span className="min-w-0 flex-1 type-callout font-medium text-foreground">
                    {t("pages:chatRight.filesChanged", { count: totalFiles })}
                  </span>
                  <DiffCounts added={totalAdded} removed={totalRemoved} showZero={false} className="type-footnote" />
                </button>
              )}
              {nonPrOutputs.map(([kind, title, location, artId]) => {
                const href = safeUrl(location)
                return (
                  <button
                    key={artId || `${kind}-${title}`}
                    type="button"
                    onClick={() => {
                      if (href) {
                        window.open(href, "_blank", "noopener,noreferrer")
                      } else {
                        go(`#/items/${item.id}`)
                      }
                    }}
                    className="flex w-full items-center gap-2 rounded-md px-1 py-1 text-left type-footnote transition-colors hover:bg-accent/50 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
                  >
                    <FileTextIcon
                      className="size-3.5 shrink-0 text-muted-foreground"
                      strokeWidth={1.75}
                      aria-hidden
                    />
                    <span className="min-w-0 flex-1 truncate text-foreground">{title}</span>
                    {location && (
                      <span className="max-w-28 shrink-0 truncate font-mono text-tertiary">
                        {location}
                      </span>
                    )}
                  </button>
                )
              })}
            </div>
          )}
        </section>

        {/* 4. 最近动作 */}
        <RecentActionsSection
          actions={recentActions}
          scrollEl={scrollEl}
          resetKey={item.id}
          layoutKey={`${item.id}:${planSteps.length}:${Boolean(origin)}:${prs.length}:${totalFiles}:${nonPrOutputs.length}:${decisionCards.length}:${targetedDecisionSettled}`}
        />
      </div>
    </ScrollPane>
  )
}

function SessionOrTodoFallbackOverview({
  target,
  todos,
}: {
  target: SelectedChatTarget
  todos: Todo[] | null
}) {
  const t = useT()
  useStore()
  useViewKinds(["decision", "session"])
  const openDecs = useOpenDecisions()
  const ready = useShellSelector(() => st.ready)
  const [scrollEl, setScrollEl] = useState<HTMLDivElement | null>(null)

  const session = target.entityKind === "session" ? getSession(target.entityId) : undefined
  const todo =
    target.entityKind === "todo" ? todos?.find((x) => x.id === target.entityId) : undefined
  const targetDecisionId = target.entityKind === "decision" ? target.entityId : null
  const standaloneDecision = targetDecisionId
    ? openDecs.find((d) => d.id === targetDecisionId)
    : undefined
  const standaloneCard = standaloneDecision ? decisionCard(standaloneDecision) : null
  const standaloneSettled = useDecisionSettled(targetDecisionId)
  const sessionList = useMemo(() => (session ? [session.id] : []), [session?.id])
  const transcripts = useTranscripts(sessionList, sessionList)
  const evGroups = useMemo(
    () =>
      transcripts
        .filter((tr): tr is Transcript => !!tr)
        .map((tr) => tr.turns.flatMap((turn) => turn.ev)),
    [transcripts],
  )
  const actions = useMemo(() => extractRecentActions(evGroups), [evGroups])

  if (todo) {
    const excerpt = todo.sources?.find((s) => s.excerpt)?.excerpt || todo.due_quote || ""
    return (
      <ScrollPane testAttr={{ "data-chat-right-panel": "overview" }}>
        <div className="flex flex-col gap-4 px-4 pb-6 pt-4">
          <div className="flex flex-col gap-1.5" data-chat-right-summary>
            <div className="flex items-start justify-between gap-2">
              <h2 className="type-headline text-foreground">{todo.text}</h2>
              <div className="flex shrink-0 items-center gap-1">
                <Badge tone={todo.state === "done" ? "success" : "info"} size="sm">
                  {todo.source !== "you"
                    ? inferredTodoBadgeLabel(t, todo.inferred_kind, todo.source)
                    : t("pages:chatRight.todoMeta")}
                </Badge>
                {todo.state === "open" && todo.source === "steve" && (
                  <Button
                    type="button"
                    size="icon-sm"
                    variant="ghost"
                    className="size-7 text-muted-foreground hover:text-destructive"
                    aria-label={t("todos:action.removeInferred")}
                    title={t("todos:action.removeInferred")}
                    data-todo-remove={todo.id}
                    onClick={() => void drop(todo)}
                  >
                    <XIcon className="size-3.5" />
                  </Button>
                )}
              </div>
            </div>
            {todo.matter?.title && (
              <div className="type-footnote text-muted-foreground">{todo.matter.title}</div>
            )}
          </div>
          {(excerpt || (todo.sources?.length ?? 0) > 0) && (
            <section className="flex flex-col gap-2">
              <SectionLabel>{t("pages:chatRight.section.origin")}</SectionLabel>
              {excerpt && (
                <div className="rounded-xl bg-muted/60 px-3.5 py-2.5 type-callout whitespace-pre-wrap text-foreground/90">
                  {excerpt}
                </div>
              )}
              {todo.sources?.length > 0 && (
                <div className="flex flex-col gap-1">
                  {todo.sources.map((s) => (
                    <div key={s.conv + s.message} className="type-footnote text-muted-foreground">
                      {s.href ? (
                        <a href={s.href} className="inline-flex items-center gap-1 hover:text-foreground hover:underline" data-todo-source-link>
                          <span>{s.name ?? s.conv}</span>
                          <ExternalLinkIcon className="size-3" aria-hidden />
                        </a>
                      ) : (
                        <span>{s.name ?? s.conv}</span>
                      )}
                    </div>
                  ))}
                </div>
              )}
            </section>
          )}
        </div>
      </ScrollPane>
    )
  }

  if (standaloneCard) {
    return (
      <ScrollPane testAttr={{ "data-chat-right-panel": "overview" }}>
        <div className="flex min-w-0 flex-col gap-3 px-4 pb-6 pt-3.5" data-chat-right-decision>
          <DecisionCard key={standaloneCard.w.decision} i={standaloneCard.i} w={standaloneCard.w} />
        </div>
      </ScrollPane>
    )
  }

  if (targetDecisionId && standaloneSettled) {
    return (
      <div className="p-4">
        <DecisionSettledBanner decisionId={targetDecisionId} className="py-2.5" />
      </div>
    )
  }

  if (targetDecisionId && !ready) {
    return (
      <div className="flex flex-1 items-center justify-center p-6 type-callout text-muted-foreground">
        <Spinner className="mr-2 size-4" />
        <span>{t("pages:chatRight.loadingItem")}</span>
      </div>
    )
  }

  if (session) {
    return (
      <ScrollPane onScrollEl={setScrollEl} testAttr={{ "data-chat-right-panel": "overview" }}>
        <div className="flex flex-col gap-4 px-4 pb-6 pt-4">
          <div className="flex flex-col gap-1.5" data-chat-right-summary>
            <div className="flex items-start justify-between gap-2">
              <h2 className="type-headline text-foreground">{session.title || session.id}</h2>
              <Badge tone={session.st === "run" ? "info" : "neutral"} size="sm">
                {sessionStateLabel(t, session.st)}
              </Badge>
            </div>
            <div className="flex flex-wrap gap-1.5 type-footnote text-muted-foreground">
              <span className="font-mono">{session.id}</span>
              {session.m && <span>· {session.m}</span>}
            </div>
            <div className="type-footnote text-muted-foreground">
              {t("pages:chatRight.sessionNote")}
            </div>
          </div>
          <RecentActionsSection actions={actions} scrollEl={scrollEl} resetKey={session.id} />
        </div>
      </ScrollPane>
    )
  }

  return (
    <div className="p-4">
      <Blank>{t("pages:chatRight.missingItem")}</Blank>
    </div>
  )
}

function HunkedDiffContent({ path, patch }: { path: string; patch: string }) {
  const t = useT()
  const [expanded, setExpanded] = useState(false)
  const hunks = useMemo(() => splitUnifiedDiffHunks(patch), [patch])
  const extraHunks: DiffHunk[] = useMemo(() => hunks.slice(1), [hunks])
  const foldedSummary = useMemo(() => summarizeFoldedHunks(extraHunks), [extraHunks])

  if (hunks.length === 0) {
    return (
      <div className="px-3 py-2 type-footnote text-muted-foreground">
        {t("pages:chatRight.diffEmpty")}
      </div>
    )
  }

  const firstHunk = hunks[0]

  return (
    <div className="flex flex-col">
      <pre className="overflow-x-auto py-1.5 font-mono text-[11.5px] leading-[18px]">
        {renderUnifiedDiffLines(firstHunk.lines)}
      </pre>
      {extraHunks.length > 0 && !expanded && (
        <button
          type="button"
          onClick={() => setExpanded(true)}
          data-chat-right-hunk-fold={path}
          className="flex w-full items-center gap-2 border-t border-border/60 bg-muted/45 px-3 py-1.5 text-left type-footnote text-muted-foreground transition-colors hover:bg-muted/80 hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-inset"
        >
          <ChevronDownIcon className="size-3.5 shrink-0" aria-hidden />
          <span className="tabular-nums">
            {t("pages:chatRight.foldedHunks", {
              count: foldedSummary.count,
              added: foldedSummary.added,
              removed: foldedSummary.removed,
            })}
          </span>
        </button>
      )}
      {extraHunks.length > 0 && expanded && (
        <div className="border-t border-border/60" data-chat-right-hunk-expanded={path}>
          {extraHunks.map((h) => (
            <pre
              key={h.index}
              className="overflow-x-auto border-b border-border/40 py-1.5 font-mono text-[11.5px] leading-[18px] last:border-b-0"
            >
              {renderUnifiedDiffLines(h.lines)}
            </pre>
          ))}
          <button
            type="button"
            onClick={() => setExpanded(false)}
            className="flex w-full items-center gap-1.5 border-t border-border/60 bg-muted/35 px-3 py-1 type-footnote text-muted-foreground hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-inset"
          >
            {t("pages:chatRight.collapseHunks")}
          </button>
        </div>
      )}
    </div>
  )
}

function DiffFileCard({
  itemId,
  file,
  head,
  gitStatus,
  sessionIds,
  transcripts,
  activated,
  onActivate,
  cardRef,
}: {
  itemId: string | null
  file: ItemGitDiffFile | SessionFileSummary
  head?: string | null
  gitStatus?: ItemGitResponse["status"] | null
  sessionIds: string[]
  transcripts: readonly (Transcript | undefined)[]
  activated: boolean
  onActivate: () => void
  cardRef: (el: HTMLElement | null) => void
}) {
  const t = useT()
  const path = file.path
  const oldPath = "old_path" in file ? file.old_path : null
  const isBinary = "binary" in file ? !!file.binary : false
  const canTryLive =
    !!itemId && (gitStatus == null || gitStatus === "ready" || gitStatus === "no_branch")
  const diffQuery = useItemGitDiff(itemId, path, {
    oldPath: oldPath ?? null,
    head: head ?? null,
    enabled: activated && canTryLive && !isBinary,
  })
  const diff = diffQuery.data ?? null
  const transcriptPatch = useMemo(
    () => getSessionFilePatch(sessionIds, path),
    [path, sessionIds, transcripts],
  )

  return (
    <article
      ref={cardRef}
      className="overflow-clip rounded-lg border border-border/65 bg-card"
      data-chat-right-diff-card={path}
    >
      <header
        className="sticky top-0 z-10 flex items-center gap-2 border-b border-border/55 bg-card/95 px-2.5 py-1.5 backdrop-blur-sm"
        data-chat-right-diff-filehead={path}
      >
        <FileCodeIcon
          className="size-3.5 shrink-0 text-muted-foreground"
          strokeWidth={1.75}
          aria-hidden
        />
        <span
          className="min-w-0 flex-1 truncate font-mono type-footnote font-medium text-foreground"
          title={path}
        >
          {path}
        </span>
        <DiffCounts added={file.added} removed={file.removed} className="shrink-0 type-footnote" />
      </header>

      {isBinary || diff?.binary ? (
        <div className="px-2.5 py-2 type-footnote text-muted-foreground">
          {t("pages:chatRight.diffBinary")}
        </div>
      ) : !activated && canTryLive ? (
        <div className="px-2.5 py-2">
          <button
            type="button"
            onClick={onActivate}
            data-chat-right-load-diff={path}
            className="rounded type-footnote text-muted-foreground transition-colors hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
          >
            {t("pages:chatRight.loadDiff")}
          </button>
        </div>
      ) : canTryLive && diffQuery.loading && !diff ? (
        <div className="flex items-center gap-2 px-2.5 py-2.5 type-footnote text-muted-foreground">
          <Spinner className="size-3.5" />
          <span>{t("pages:chatRight.diffLoading")}</span>
        </div>
      ) : diff?.status === "ready" ? (
        <div>
          {diff.truncated && (
            <div className="bg-attention/10 px-2.5 py-1.5 type-footnote text-attention">
              {t("pages:chatRight.diffTruncated")}
            </div>
          )}
          <HunkedDiffContent path={path} patch={diff.patch} />
        </div>
      ) : transcriptPatch ? (
        <div>
          <div className="bg-muted/55 px-2.5 py-1.5 type-footnote text-muted-foreground">
            {t("pages:chatRight.diffTranscriptFallback")}
          </div>
          <HunkedDiffContent path={path} patch={transcriptPatch} />
        </div>
      ) : (
        <div className="px-2.5 py-2 type-footnote text-muted-foreground">
          {t("pages:chatRight.diffEmpty")}
        </div>
      )}
    </article>
  )
}

function ItemChangesView({
  item,
  git,
  sessionIds,
}: {
  item: Item | null
  git: ItemGitResponse | null
  sessionIds: string[]
}) {
  const t = useT()
  const [scrollEl, setScrollEl] = useState<HTMLDivElement | null>(null)
  const latestSession = sessionIds.at(-1)
  const needsTranscriptFallback = !item || (git !== null && git.status !== "ready")
  const loadIds = useMemo(
    () => (needsTranscriptFallback && latestSession ? [latestSession] : []),
    [needsTranscriptFallback, latestSession],
  )
  const transcripts = useTranscripts(sessionIds, loadIds)

  const sessionFiles = useMemo(() => aggregateSessionFiles(sessionIds), [sessionIds, transcripts])
  const files: Array<ItemGitDiffFile | SessionFileSummary> =
    git?.status === "ready" ? git.files : sessionFiles

  const fileListKey = `${item?.id ?? "s"}:${files.map((f) => f.path).join(",")}`
  const [activatedPaths, setActivatedPaths] = useState<Set<string>>(() => {
    const init = new Set<string>()
    for (const f of files.slice(0, INITIAL_EAGER_DIFF_FILES)) init.add(f.path)
    return init
  })
  const prevKeyRef = useRef(fileListKey)
  useEffect(() => {
    if (prevKeyRef.current !== fileListKey) {
      prevKeyRef.current = fileListKey
      const next = new Set<string>()
      for (const f of files.slice(0, INITIAL_EAGER_DIFF_FILES)) next.add(f.path)
      setActivatedPaths(next)
    }
  }, [fileListKey, files])

  const activatePath = useCallback((path: string) => {
    setActivatedPaths((prev) => {
      if (prev.has(path)) return prev
      const next = new Set(prev)
      next.add(path)
      return next
    })
  }, [])

  const branch = git?.branch ?? item?.branch ?? null
  const { prs, release } = useMemo(
    () => (item ? partitionItemOutputs({ outs: item.outs, rel: item.rel }) : { prs: [], release: null }),
    [item],
  )
  const totalFiles = git?.status === "ready" ? git.total_files : files.length
  const totalAdded =
    git?.status === "ready" ? git.total_added : files.reduce((s, f) => s + f.added, 0)
  const totalRemoved =
    git?.status === "ready" ? git.total_removed : files.reduce((s, f) => s + f.removed, 0)

  const cardRefs = useRef(new Map<string, HTMLElement>())

  useEffect(() => {
    if (!scrollEl || typeof IntersectionObserver === "undefined") return
    let observer: IntersectionObserver | null = null
    const startObserve = () => {
      if (observer) return
      observer = new IntersectionObserver(
        (entries) => {
          for (const entry of entries) {
            if (!entry.isIntersecting) continue
            const p = entry.target.getAttribute("data-chat-right-diff-card")
            if (p) activatePath(p)
          }
        },
        { root: scrollEl, rootMargin: "160px 0px", threshold: 0.01 },
      )
      for (const [p, el] of cardRefs.current) {
        if (!activatedPaths.has(p)) observer.observe(el)
      }
    }
    if (scrollEl.scrollTop > 16) startObserve()
    const onScroll = () => {
      if (scrollEl.scrollTop > 16) startObserve()
    }
    scrollEl.addEventListener("scroll", onScroll, { passive: true })
    return () => {
      scrollEl.removeEventListener("scroll", onScroll)
      observer?.disconnect()
    }
  }, [scrollEl, fileListKey, activatedPaths, activatePath])

  const scrollToFile = (path: string) => {
    activatePath(path)
    const el = cardRefs.current.get(path)
    if (!el) return
    el.scrollIntoView({
      behavior: reducedMotion() ? "auto" : "smooth",
      block: "start",
    })
  }

  return (
    <ScrollPane onScrollEl={setScrollEl} testAttr={{ "data-chat-right-panel": "changes" }}>
      <div className="flex min-w-0 flex-col gap-3 px-3 pb-6 pt-3">
        {(branch || prs.length > 0 || files.length > 0) && (
          <div
            className="flex min-w-0 flex-col gap-1 border-b border-border/55 pb-2.5"
            data-chat-right-diff-summary
          >
            <div className="flex min-w-0 items-center gap-2">
              {branch && (
                <span className="inline-flex min-w-0 flex-1 items-center gap-1 font-mono type-footnote text-foreground">
                  <GitBranchIcon
                    className="size-3.5 shrink-0 text-muted-foreground"
                    strokeWidth={1.75}
                    aria-hidden
                  />
                  <span className="truncate">{branch}</span>
                </span>
              )}
              <span className="ml-auto shrink-0 whitespace-nowrap font-mono type-footnote tabular-nums text-muted-foreground">
                {t("pages:chatRight.filesChanged", { count: totalFiles })} ·{" "}
                <DiffCounts added={totalAdded} removed={totalRemoved} />
              </span>
            </div>
            {prs.map((prItem, idx) => (
              <PrRow
                key={prItem.id}
                pr={prItem}
                release={prs.length === 1 && idx === 0 ? release : null}
              />
            ))}
            {release && prs.length !== 1 && (
              <div className="flex items-center py-1">
                <Badge tone={releaseBadgeTone(release.tone)} size="sm">
                  {release.label}
                </Badge>
              </div>
            )}
          </div>
        )}

        {files.length === 0 ? (
          <Blank className="px-3.5 py-4 type-callout">
            {t("pages:chatRight.noChanges")}
          </Blank>
        ) : (
          <>
            <div
              className="flex flex-col gap-0.5 border-b border-border/55 pb-2"
              data-chat-right-diff-files
            >
              {files.map((f) => (
                <button
                  key={f.path}
                  type="button"
                  onClick={() => scrollToFile(f.path)}
                  data-chat-right-file-jump={f.path}
                  className="flex min-w-0 items-center gap-2 rounded-md px-1.5 py-1 text-left transition-colors hover:bg-accent/60 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
                >
                  <span className="min-w-0 flex-1 truncate font-mono type-footnote text-foreground">
                    {f.path}
                  </span>
                  <DiffCounts added={f.added} removed={f.removed} className="shrink-0 type-footnote" />
                </button>
              ))}
            </div>

            <div className="flex flex-col gap-2.5" data-chat-right-diff-cards>
              {files.map((f) => (
                <DiffFileCard
                  key={`${item?.id ?? "s"}:${f.path}`}
                  itemId={item?.id ?? null}
                  file={f}
                  head={git?.head ?? null}
                  gitStatus={git?.status ?? null}
                  sessionIds={sessionIds}
                  transcripts={transcripts}
                  activated={activatedPaths.has(f.path)}
                  onActivate={() => activatePath(f.path)}
                  cardRef={(el) => {
                    if (el) cardRefs.current.set(f.path, el)
                    else cardRefs.current.delete(f.path)
                  }}
                />
              ))}
            </div>
          </>
        )}
      </div>
    </ScrollPane>
  )
}

function TodayRightView({
  open,
  tz,
  onOpenItem,
}: {
  open: boolean
  tz: string
  onOpenItem?: (itemId: string) => void
}) {
  const t = useT()
  const currentLang = lang()
  const now = useMinute()
  const wsId = useShellSelector(() => st.workspace?.id ?? null)
  const { noticesRequested } = useRail()
  const userTz = useUserTimezone()?.effective || ""

  const [agenda, setAgenda] = useState<Agenda | null>(null)
  const [calError, setCalError] = useState<string | null>(null)
  const [wsTodos, setWsTodos] = useState<Todo[] | null>(null)

  useEffect(() => {
    setAgenda(null)
    setCalError(null)
  }, [wsId])

  const preModel = useMemo(
    () =>
      buildTodayTimelineModel({
        events: agenda?.events ?? [],
        todos: wsTodos ?? [],
        nowMs: now,
        tz,
      }),
    [agenda, wsTodos, now, tz],
  )

  const tomorrowWeekday = useMemo(() => {
    try {
      const locale = currentLang === "zh-CN" ? "zh-CN" : "en-US"
      return new Intl.DateTimeFormat(locale, {
        weekday: "short",
        timeZone: "UTC",
      }).format(dateForName(preModel.tomorrowDay))
    } catch {
      return ""
    }
  }, [preModel.tomorrowDay, currentLang])

  const todayDateLabel = useMemo(() => {
    try {
      const locale = currentLang === "zh-CN" ? "zh-CN" : "en-US"
      return new Intl.DateTimeFormat(locale, {
        weekday: "short",
        month: "short",
        day: "numeric",
        timeZone: "UTC",
      }).format(dateForName(preModel.todayDay))
    } catch {
      return ""
    }
  }, [preModel.todayDay, currentLang])

  const startMin = preModel.startHour * 60
  const totalHeightPx = preModel.hours.length * TIMELINE_HOUR_HEIGHT_PX
  const pxPerMin = TIMELINE_HOUR_HEIGHT_PX / 60

  return (
    <>
      {wsId && open && (
        <>
          <CalendarRangeReader
            key={wsId}
            from={preModel.todayDay}
            to={preModel.tomorrowDay}
            userTz={userTz}
            onAgenda={setAgenda}
            onError={setCalError}
          />
          <WorkspaceTodosReader onTodos={setWsTodos} />
        </>
      )}
      <PanelHead
        title={t("pages:chatRight.today.title")}
        closeLabel={t("pages:chatRight.hideRail")}
        onClose={toggleRail}
        closeTest="data-rail-close"
        data-rail-head
      >
        {todayDateLabel && (
          <span className="truncate type-footnote text-muted-foreground">
            {todayDateLabel}
          </span>
        )}
      </PanelHead>

      <ScrollPane testAttr={{ "data-chat-right-panel": "today" }}>
        <div className="flex min-w-0 flex-col gap-4 px-4 pb-6 pt-3">
          {calError && (
            <div className="py-1 type-footnote text-muted-foreground" data-chat-right-calendar-error>
              {t("pages:chatRight.today.calendarUnavailable")}
            </div>
          )}

          {preModel.allDayEvents.length > 0 && (
            <div className="flex flex-col divide-y divide-border/50 border-b border-border/50 pb-1" data-chat-right-today-allday>
              {preModel.allDayEvents.map((e) => (
                <div
                  key={e.id}
                  className="flex items-center gap-2 py-1 type-footnote"
                >
                  <span className="size-1.5 shrink-0 rounded-full bg-muted-foreground/50" aria-hidden />
                  <span className="shrink-0 font-medium text-muted-foreground">
                    {t("pages:chatRight.today.allDay")}
                  </span>
                  <span className="min-w-0 flex-1 truncate text-foreground">
                    {e.title}
                  </span>
                </div>
              ))}
            </div>
          )}

          {/* Day Schedule (collapse empty 10-hour grid when no timed meetings exist today) */}
          <section className="min-w-0" data-chat-right-today-timeline>
            {preModel.timedEvents.length > 0 ? (
              <div
                className="relative mt-1.5 mb-2 select-none"
                style={{ height: `${totalHeightPx}px` }}
              >
                {/* Hourly hairlines + time gutter */}
                {preModel.hours.map((hour, idx) => {
                  const topPx = idx * TIMELINE_HOUR_HEIGHT_PX
                  const hideLabel =
                    preModel.showNowLine &&
                    Math.abs(hour * 60 - preModel.nowMinutes) <= NOW_LABEL_COLLISION_MIN
                  return (
                    <div
                      key={hour}
                      className="pointer-events-none absolute inset-x-0 flex items-start"
                      style={{
                        top: `${topPx}px`,
                        height: `${TIMELINE_HOUR_HEIGHT_PX}px`,
                      }}
                    >
                      <span
                        className={cn(
                          "w-11 shrink-0 -translate-y-2 pr-2 text-right font-mono type-footnote tabular-nums text-tertiary",
                          hideLabel && "opacity-0",
                        )}
                      >
                        {`${String(hour).padStart(2, "0")}:00`}
                      </span>
                      <div className="flex-1 border-t border-border/50" />
                    </div>
                  )
                })}
                {/* Closing hour tick at end of timeline */}
                <div
                  className="pointer-events-none absolute inset-x-0 flex items-start"
                  style={{ top: `${totalHeightPx}px` }}
                >
                  <span
                    className={cn(
                      "w-11 shrink-0 -translate-y-2 pr-2 text-right font-mono type-footnote tabular-nums text-tertiary",
                      preModel.showNowLine &&
                        Math.abs(preModel.endHour * 60 - preModel.nowMinutes) <=
                          NOW_LABEL_COLLISION_MIN &&
                        "opacity-0",
                    )}
                  >
                    {`${String(preModel.endHour).padStart(2, "0")}:00`}
                  </span>
                  <div className="flex-1 border-t border-border/50" />
                </div>

                {/* Red Now horizontal hairline strictly beneath meeting cards (z-[5]) */}
                {preModel.showNowLine && (
                  <div
                    className="pointer-events-none absolute left-11 right-0 z-[5] h-[1.5px] -translate-y-1/2 bg-destructive"
                    style={{
                      top: `${(preModel.nowMinutes - startMin) * pxPerMin}px`,
                    }}
                    aria-hidden
                    data-chat-right-now-bar
                  />
                )}

                {/* Event column (z-10 cards occlude horizontal now bar cleanly) */}
                <div className="absolute inset-y-0 left-11 right-0">
                  {preModel.timedEvents.map((ev) => {
                    const compactInline = ev.heightPx < TIMELINE_EVENT_COMPACT_HEIGHT_PX
                    const leftStyle = `${(ev.col / ev.cols) * 100}%`
                    const widthStyle =
                      ev.col + ev.span === ev.cols
                        ? `${(ev.span / ev.cols) * 100}%`
                        : `calc(${(ev.span / ev.cols) * 100}% - 2px)`
                    const fullRange = `${ev.startHm}–${ev.endHm}`
                    const timeText = ev.cols >= 2 ? ev.startHm : fullRange
                    const eventTitleTip = ev.location
                      ? `${ev.title} · ${fullRange} · ${ev.location}`
                      : `${ev.title} · ${fullRange}`
                    return (
                      <div
                        key={ev.id}
                        data-chat-right-today-event={ev.id}
                        data-status={ev.status}
                        title={eventTitleTip}
                        className={cn(
                          "absolute z-10 flex flex-col justify-center overflow-hidden rounded-md border py-0.5",
                          ev.cols >= 2 ? "px-1.5" : "px-2",
                          ev.status === "past" && "border-border/55 bg-sidebar",
                          ev.status === "upcoming" && "border-border/70 bg-card",
                          ev.status === "current" &&
                            "border-blue/45 border-l-2 border-l-blue bg-[color-mix(in_srgb,var(--blue)_9%,var(--card))]",
                        )}
                        style={{
                          top: `${ev.topPx}px`,
                          height: `${ev.heightPx}px`,
                          left: leftStyle,
                          width: widthStyle,
                        }}
                      >
                        {compactInline ? (
                          <div
                            data-chat-right-event-row
                            className={cn(
                              "flex min-w-0 items-center truncate type-footnote",
                              ev.cols >= 2 ? "gap-1" : "gap-1.5",
                            )}
                          >
                            <span
                              data-chat-right-event-title
                              className={cn(
                                "min-w-[1.5rem] flex-1 truncate font-medium",
                                ev.status === "past" ? "text-muted-foreground" : "text-foreground",
                              )}
                            >
                              {ev.title}
                            </span>
                            <span
                              data-chat-right-event-time
                              className="shrink-0 font-mono type-label tabular-nums text-tertiary"
                            >
                              {timeText}
                            </span>
                          </div>
                        ) : (
                          <>
                            <div
                              data-chat-right-event-title
                              className={cn(
                                "truncate type-footnote font-medium",
                                ev.status === "past" ? "text-muted-foreground" : "text-foreground",
                              )}
                            >
                              {ev.title}
                            </div>
                            <div className="flex min-w-0 items-center gap-1.5 truncate type-label text-muted-foreground tabular-nums">
                              <span data-chat-right-event-time className="shrink-0 font-mono">
                                {timeText}
                              </span>
                              {ev.location && ev.cols === 1 && (
                                <span className="inline-flex min-w-0 items-center gap-0.5 truncate">
                                  <MapPinIcon className="size-2.5 shrink-0" aria-hidden />
                                  <span className="truncate">{ev.location}</span>
                                </span>
                              )}
                            </div>
                          </>
                        )}
                      </div>
                    )
                  })}
                </div>

                {/* Red Now gutter clock & dot above cards */}
                {preModel.showNowLine && (
                  <div
                    className="pointer-events-none absolute left-0 z-20 flex -translate-y-1/2 items-center"
                    style={{
                      top: `${(preModel.nowMinutes - startMin) * pxPerMin}px`,
                    }}
                    aria-label={t("pages:chatRight.today.now")}
                    data-chat-right-now-line
                  >
                    <span className="w-11 shrink-0 bg-sidebar pr-2 text-right font-mono type-label font-medium tabular-nums text-destructive">
                      {hmIn(now, tz)}
                    </span>
                    <span
                      className="-ml-1 size-2 shrink-0 rounded-full bg-destructive"
                      aria-hidden
                    />
                  </div>
                )}
              </div>
            ) : (
              agenda !== null &&
              preModel.allDayEvents.length === 0 &&
              !calError && (
                <div
                  data-chat-right-today-empty
                  className="py-1 type-footnote text-muted-foreground"
                >
                  {t("pages:chatRight.today.noEvents")}
                </div>
              )
            )}
          </section>

          {/* 明天 · 周X */}
          <section className="min-w-0" data-chat-right-tomorrow>
            <SectionLabel>
              {t("pages:chatRight.today.tomorrowPrefix", {
                weekday: tomorrowWeekday,
              })}
            </SectionLabel>
            {preModel.tomorrowEntries.length === 0 ? (
              (agenda !== null || calError !== null) && (
                <div className="py-1 type-footnote text-muted-foreground" data-chat-right-tomorrow-empty>
                  {t("pages:chatRight.today.tomorrowEmpty")}
                </div>
              )
            ) : (
              <div className="flex flex-col divide-y divide-border/50 border-t border-border/50">
                {preModel.tomorrowEntries.map((entry) => {
                  const rowBody = (
                    <>
                      {entry.kind === "meeting" ? (
                        <span className="size-1.5 shrink-0 rounded-full bg-muted-foreground/60" aria-hidden />
                      ) : (
                        <span
                          className="size-3 shrink-0 rounded-full border border-tertiary/80"
                          aria-hidden
                        />
                      )}
                      {entry.timeLabel && (
                        <span className="shrink-0 font-mono type-footnote tabular-nums text-muted-foreground">
                          {entry.timeLabel}
                        </span>
                      )}
                      <span className="min-w-0 flex-1 truncate type-footnote font-medium text-foreground">
                        {entry.title}
                      </span>
                      {entry.note && (
                        <span className="max-w-28 shrink-0 truncate type-label text-muted-foreground">
                          {entry.note}
                        </span>
                      )}
                      {entry.kind === "todo" && (
                        <span className="shrink-0 rounded bg-muted px-1.5 py-0.5 type-label text-muted-foreground">
                          {t("pages:chatRight.today.dueTag")}
                        </span>
                      )}
                    </>
                  )
                  return entry.href ? (
                    <a
                      key={entry.key}
                      href={entry.href}
                      data-chat-right-tomorrow-entry={entry.key}
                      className="flex min-w-0 items-center gap-2 rounded-sm px-1 py-1.5 transition-colors hover:bg-accent/50 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
                    >
                      {rowBody}
                    </a>
                  ) : (
                    <div
                      key={entry.key}
                      data-chat-right-tomorrow-entry={entry.key}
                      className="flex min-w-0 items-center gap-2 px-1 py-1.5"
                    >
                      {rowBody}
                    </div>
                  )
                })}
              </div>
            )}
          </section>

          {noticesRequested && <NoticesSection active={open} onOpenItem={onOpenItem} />}
        </div>
      </ScrollPane>
    </>
  )
}

function SelectedMatterBody({
  target,
  onSelectTab,
  onClearTarget,
}: {
  target: SelectedChatTarget
  onSelectTab: (tab: ChatRightTab) => void
  onClearTarget: () => void
}) {
  const t = useT()
  const itemId = target.itemId ?? (target.entityKind === "item" ? target.entityId : "")
  const detailItem = useItemDetail(itemId, !!itemId)
  const itemKnown = itemId ? !!itemView(itemId) : false

  const [wsTodos, setWsTodos] = useState<Todo[] | null>(null)
  const sessionKey = detailItem ? detailItem.ss.join(",") : target.sessionId ?? ""
  const sessionIds = useMemo(() => (sessionKey ? sessionKey.split(",") : []), [sessionKey])
  const gitQuery = useItemGit(
    detailItem?.id ?? null,
    detailItem ? `${detailItem.updated}:${sessionKey}` : undefined,
    !!detailItem,
  )
  const git = gitQuery.data ?? null

  const diffSummary = useMemo(() => {
    if (git?.status === "ready") {
      return { added: git.total_added, removed: git.total_removed }
    }
    return null
  }, [git])

  const isStandaloneDecision =
    target.entityKind === "decision" && !target.itemId && !target.sessionId

  return (
    <>
      {target.entityKind === "todo" && <WorkspaceTodosReader onTodos={setWsTodos} />}
      <MatterRightHeader
        target={target}
        detailItem={detailItem ?? null}
        onSelectTab={onSelectTab}
        onClearTarget={onClearTarget}
        diffSummary={diffSummary}
      />
      {itemId && !detailItem && itemKnown ? (
        <div className="flex flex-1 items-center justify-center p-6 type-callout text-muted-foreground">
          <Spinner className="mr-2 size-4" />
          <span>{t("pages:chatRight.loadingItem")}</span>
        </div>
      ) : !isStandaloneDecision && target.tab === "changes" ? (
        <ItemChangesView
          key={detailItem?.id ?? target.key}
          item={detailItem ?? null}
          git={git}
          sessionIds={sessionIds}
        />
      ) : detailItem ? (
        <ItemOverviewView
          key={detailItem.id}
          target={target}
          item={detailItem}
          git={git}
          onSelectTab={onSelectTab}
        />
      ) : (
        <SessionOrTodoFallbackOverview target={target} todos={wsTodos} />
      )}
    </>
  )
}

export function ChatRightRail({
  selectedTarget,
  onSelectTab,
  onClearTarget,
  onOpenItem,
  tz,
}: {
  selectedTarget: SelectedChatTarget | null
  onSelectTab: (tab: ChatRightTab) => void
  onClearTarget: () => void
  onOpenItem?: (itemId: string) => void
  tz: string
}) {
  const t = useT()
  const { railOpen, sheetOpen } = useRail()
  const isWide = useMedia("(min-width: 1024px)")
  const isXl = useMedia("(min-width: 1280px)")
  const isOverlayOpen = !isXl && isWide && railOpen

  const restoreTodayFocusRef = useRef(false)
  const prevTargetKeyRef = useRef<string | null>(selectedTarget?.key ?? null)

  const overlayOpenerRef = useRef<HTMLElement | null>(null)
  const overlayFocusedRef = useRef(false)
  const wasOverlayOpenRef = useRef(false)

  const handleClearTarget = useCallback(() => {
    const active = document.activeElement
    const asideEl = document.querySelector('[data-rail="aside"]')
    const sheetEl = document.querySelector('[data-rail="sheet"]')
    if (active instanceof HTMLElement && (asideEl?.contains(active) || sheetEl?.contains(active))) {
      restoreTodayFocusRef.current = true
    }
    onClearTarget()
  }, [onClearTarget])

  useEffect(() => {
    const nextKey = selectedTarget?.key ?? null
    const prevKey = prevTargetKeyRef.current
    prevTargetKeyRef.current = nextKey
    if (prevKey && !nextKey && restoreTodayFocusRef.current) {
      restoreTodayFocusRef.current = false
      const containerSelector = isWide ? '[data-rail="aside"]' : '[data-rail="sheet"]'
      const openNow = isWide ? railOpen : sheetOpen
      if (openNow) {
        const closeBtn = document.querySelector<HTMLElement>(`${containerSelector} [data-rail-close]`)
        const fallback = document.querySelector<HTMLElement>("[data-rail-toggle]")
        ;(closeBtn ?? fallback)?.focus({ preventScroll: true })
      }
    }
  }, [selectedTarget?.key, railOpen, sheetOpen, isWide])

  useLayoutEffect(() => {
    if (isOverlayOpen && !wasOverlayOpenRef.current) {
      const active = document.activeElement
      overlayOpenerRef.current =
        active instanceof HTMLElement && active !== document.body ? active : null
      overlayFocusedRef.current = false
    }
  }, [isOverlayOpen])

  useEffect(() => {
    const wasOpen = wasOverlayOpenRef.current
    wasOverlayOpenRef.current = isOverlayOpen
    if (wasOpen && !isOverlayOpen) {
      if (overlayFocusedRef.current || document.activeElement === document.body) {
        const opener = overlayOpenerRef.current
        const targetEl =
          opener && opener !== document.body && opener.isConnected
            ? opener
            : document.querySelector<HTMLElement>("[data-rail-toggle]")
        targetEl?.focus({ preventScroll: true })
      }
      overlayFocusedRef.current = false
    }
  }, [isOverlayOpen])

  useEffect(() => {
    if (!isOverlayOpen) return
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key !== "Escape" || event.defaultPrevented) return
      if (isEditableKeyboardTarget(event.target)) return
      event.preventDefault()
      toggleRail()
    }
    window.addEventListener("keydown", onKeyDown)
    return () => window.removeEventListener("keydown", onKeyDown)
  }, [isOverlayOpen])

  const content = selectedTarget ? (
    <SelectedMatterBody
      target={selectedTarget}
      onSelectTab={onSelectTab}
      onClearTarget={handleClearTarget}
    />
  ) : (
    <TodayRightView
      open={isWide ? railOpen : sheetOpen}
      tz={tz}
      onOpenItem={onOpenItem}
    />
  )

  const panelLabel = t("pages:chatRight.panelTitle")

  return (
    <>
      {isXl && (
        <SidePanel
          open={railOpen}
          widthClass={RIGHT_RAIL_WIDTH_CLASS}
          fallbackFocusSelector="[data-rail-toggle]"
          test={{ "data-rail": "aside", "aria-label": panelLabel }}
        >
          {content}
        </SidePanel>
      )}
      {isOverlayOpen && (
        <aside
          aria-label={panelLabel}
          data-rail="aside"
          data-rail-overlay="true"
          onFocusCapture={() => {
            overlayFocusedRef.current = true
          }}
          className="side-panel-body absolute inset-y-0 right-0 z-20 flex w-[min(420px,calc(100%-24px))] flex-col overflow-hidden border-l border-sidebar-border bg-sidebar shadow-[var(--sh-lg)]"
        >
          {content}
        </aside>
      )}
      {!isWide && (
        <Sheet open={sheetOpen} onOpenChange={setRailSheetOpen}>
          <SheetContent
            side="right"
            showCloseButton={false}
            className="w-[88vw] max-w-[380px]! gap-0 overflow-hidden bg-sidebar p-0"
            data-rail="sheet"
          >
            <SheetTitle className="sr-only">
              {selectedTarget ? panelLabel : t("pages:chatRight.today.title")}
            </SheetTitle>
            {content}
          </SheetContent>
        </Sheet>
      )}
    </>
  )
}
