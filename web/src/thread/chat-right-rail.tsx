import {
  ArrowUpRightIcon,
  CheckCircle2Icon,
  ChevronDownIcon,
  ChevronLeftIcon,
  ChevronRightIcon,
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
import { browserTz, dateForName, dayIn, hmIn, resolveTodayTz, safeUrl, type Agenda } from "@/calendar/model"
import { HarnessMark } from "@/components/harness-mark"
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
import type { GoalSummary, ItemGitDiffFile, ItemGitResponse } from "@/gen"
import { lang, useT } from "@/i18n"
import { monthDayShort } from "@/i18n/format"
import { inboxDecisionHref } from "@/inbox-link"
import {
  aggregateSessionFiles,
  getSessionFilePatch,
} from "@/item-workbench/session-files"

type SessionFileSummary = ReturnType<typeof aggregateSessionFiles>[number]
import { DigestBatchCard, DigestRollupCard, inferredTodoBadgeLabel } from "@/digest/digest-rollup-card"
import { useItemGit, useItemGitDiff } from "@/item-workbench/state"
import { isEditableKeyboardTarget } from "@/lib/keyboard"
import { reducedMotion } from "@/lib/motion"
import {
  STEVE_TOOL,
  botName,
  decisionCard,
  getSession,
  itemDecisionCards,
  itemDisplayStatus,
  st,
  useItemDetail,
  useShellSelector,
  useStore,
  useUserTimezone,
  type Item,
  type Rel,
  type Sess,
} from "@/store"
import { DecisionCard } from "@/thread/decision-card"
import { todosApi, useMinute } from "@/todos/data"
import { isExternalTodoLink, isSteveGoal, safeTodoLink, type Goal, type Todo } from "@/todos/model"
import { complete, dropNotMine } from "@/todos/parts"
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
import { TODAY_UPCOMING_MAX } from "./attention-placement"
import {
  AccountIndicator,
  ActorTag,
  CalendarRangeReader,
  NotMineButton,
  SectionRuleHeader,
  TodoCheckButton,
  WorkspaceTodosReader,
  formatStepDoneVia,
  formatStepStateLabel,
  goalSummaryExceptionBadge,
  stepStateBadgeTone,
  stepStateDotClass,
  useMedia,
} from "./attention-parts"
import {
  ACTION_ROW_GAP_PX,
  ACTION_ROW_HEIGHT_PX,
  INITIAL_EAGER_DIFF_FILES,
  MAX_VISIBLE_ACTIONS,
  MIN_VISIBLE_ACTIONS,
  buildTodayChecklistModel,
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
  type TodayChecklistModel,
  type TodayChecklistRow,
  type TodayChecklistTime,
} from "./chat-right-model"
import { threadMessages } from "./history"

const RIGHT_RAIL_WIDTH_CLASS = "w-[clamp(340px,30vw,600px)]"
const ACTIONS_BOTTOM_RESERVE_PX = 28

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
  isTodoDetail,
  todoIsSteveGoal,
  onSelectTab,
  onClearTarget,
  diffSummary,
}: {
  target: SelectedChatTarget
  detailItem?: Item | null
  isTodoDetail?: boolean
  todoIsSteveGoal?: boolean
  onSelectTab: (tab: ChatRightTab) => void
  onClearTarget: () => void
  diffSummary?: { added: number; removed: number } | null
}) {
  const t = useT()
  const openDecs = useOpenDecisions()
  const isStandaloneDecision =
    target.entityKind === "decision" && !target.itemId && !target.sessionId
  const hideTabs = isStandaloneDecision || Boolean(isTodoDetail)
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
      className="flex h-13 shrink-0 items-center gap-1.5 border-b border-sidebar-border px-3"
      data-chat-right-header
    >
      <button
        type="button"
        onClick={onClearTarget}
        data-chat-right-back-today
        className="inline-flex h-7 shrink-0 items-center gap-0.5 rounded-md px-1.5 type-footnote font-medium text-muted-foreground transition-colors hover:bg-accent hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
      >
        <ChevronLeftIcon className="size-3.5 shrink-0" aria-hidden />
        <span>{t("pages:chatRight.backToToday")}</span>
      </button>
      {hideTabs ? (
        <span className="min-w-0 truncate type-callout font-medium text-foreground">
          {isStandaloneDecision
            ? t("pages:chatRight.decideMeta")
            : todoIsSteveGoal
              ? t("pages:chatRight.goalMeta")
              : t("pages:chatRight.todoMeta")}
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
      {!hideTabs && diffSummary && (diffSummary.added > 0 || diffSummary.removed > 0) && (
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
        {!isStandaloneDecision && !todoIsSteveGoal && (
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
            <Status s={itemDisplayStatus(item)} />
          </div>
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

function SteveGoalRightOverview({ todo }: { todo: Todo }) {
  const t = useT()
  const userTz = useUserTimezone()?.effective || ""
  const resolvedTz = resolveTodayTz(userTz)
  const now = useMinute()
  const [goalDetail, setGoalDetail] = useState<Goal | null>(null)

  useEffect(() => {
    let active = true
    setGoalDetail(null)
    todosApi.get(todo.id).then(
      (detail) => {
        if (active && detail.kind === "goal" && detail.id === todo.id) {
          setGoalDetail(detail as Goal)
        }
      },
      () => {
        /* keep list snapshot summary if detail request fails */
      },
    )
    return () => {
      active = false
    }
  }, [todo.id, todo.updated])

  const activeDetail = goalDetail?.id === todo.id ? goalDetail : null
  const summary: GoalSummary = activeDetail?.goal_summary ??
    todo.goal_summary ?? {
      goal_id: todo.id,
      done_steps: todo.progress?.done ?? 0,
      total_steps: todo.progress?.total ?? 0,
      needs_owner_count: 0,
      stuck_count: 0,
      cancelled_count: 0,
      top_state: { state: "not_started" },
      steps: [],
    }
  const rawLogEntries = activeDetail?.goal_log ?? todo.goal_log ?? []
  const logEntries = [...rawLogEntries].reverse()
  const exceptionBadge = goalSummaryExceptionBadge(t, summary)
  const todayStr = dayIn(now, resolvedTz)

  return (
    <ScrollPane testAttr={{ "data-chat-right-panel": "overview" }}>
      <div className="flex flex-col gap-4 px-4 pb-6 pt-4" data-chat-right-goal={todo.id}>
        <div className="flex flex-col gap-1.5" data-chat-right-summary>
          <div className="flex items-start justify-between gap-2">
            <h2 className="type-headline text-foreground">{todo.text}</h2>
            <div className="flex shrink-0 items-center gap-1.5">
              {exceptionBadge && (
                <Badge tone={exceptionBadge.tone} size="sm" data-chat-right-goal-exception={exceptionBadge.kind}>
                  {exceptionBadge.text}
                </Badge>
              )}
              <Badge tone="neutral" size="sm" data-chat-right-goal-progress>
                {summary.done_steps}/{summary.total_steps}
              </Badge>
            </div>
          </div>
          {todo.matter?.title && (
            <div className="type-footnote text-muted-foreground">{todo.matter.title}</div>
          )}
        </div>

        <section>
          <SectionLabel>{t("pages:chatRight.section.goalSteps")}</SectionLabel>
          {summary.steps.length === 0 ? (
            <div className="type-footnote text-muted-foreground">
              {t("pages:chatTodos.steveGoal.stepsEmpty")}
            </div>
          ) : (
            <div className="flex flex-col gap-2">
              {summary.steps.map((step) => {
                const doneText = formatStepDoneVia(t, step.done_via)
                const stateLabel = formatStepStateLabel(t, step.state, step.waits, resolvedTz, now)
                return (
                  <div
                    key={step.id}
                    data-chat-right-goal-step={step.id}
                    data-step-state={step.state.state}
                    className="flex flex-col gap-1 rounded-xl border border-border/70 bg-card/60 px-3 py-2"
                  >
                    <div className="flex items-start justify-between gap-2">
                      <span className="flex min-w-0 items-baseline gap-2">
                        <span
                          className={cn("mt-1.5 size-2 shrink-0 rounded-full", stepStateDotClass(step.state))}
                          aria-hidden
                        />
                        <span className="min-w-0 type-callout text-foreground">{step.text}</span>
                      </span>
                      <Badge tone={stepStateBadgeTone(step.state)} size="sm" className="shrink-0">
                        {stateLabel}
                      </Badge>
                    </div>
                    {(doneText || step.item_id || step.decision_id) && (
                      <div className="flex flex-wrap items-center gap-2 pl-4 type-footnote text-muted-foreground">
                        {doneText && <span>{doneText}</span>}
                        {step.item_id && (
                          <a
                            href={`#/items/${step.item_id}`}
                            data-chat-goal-step-item={step.item_id}
                            className="inline-flex items-center gap-0.5 text-foreground/85 hover:underline"
                          >
                            <span>{step.item_title || t("pages:chatRight.openLinkedItem")}</span>
                            <ArrowUpRightIcon className="size-3 shrink-0" aria-hidden />
                          </a>
                        )}
                        {step.decision_id && (
                          <a
                            href={inboxDecisionHref(step.decision_id)}
                            data-chat-goal-step-decision={step.decision_id}
                            className="inline-flex items-center gap-0.5 font-medium text-attention hover:underline"
                          >
                            <span>{t("pages:chatRight.openLinkedDecision")}</span>
                            <ArrowUpRightIcon className="size-3 shrink-0" aria-hidden />
                          </a>
                        )}
                      </div>
                    )}
                  </div>
                )
              })}
            </div>
          )}
        </section>

        <section>
          <SectionLabel>{t("pages:chatRight.section.goalLog")}</SectionLabel>
          {logEntries.length === 0 ? (
            <div className="type-footnote text-muted-foreground">
              {t("pages:chatTodos.steveGoal.logEmpty")}
            </div>
          ) : (
            <div className="flex flex-col gap-1.5" data-chat-right-goal-log={todo.id}>
              {logEntries.map((entry) => {
                const sameDay = dayIn(entry.at, resolvedTz) === todayStr
                const timeText = sameDay
                  ? hmIn(entry.at, resolvedTz)
                  : `${monthDayShort(entry.at, resolvedTz)} ${hmIn(entry.at, resolvedTz)}`
                return (
                  <div
                    key={entry.id}
                    className="flex min-w-0 items-baseline gap-2 rounded-lg bg-muted/50 px-2.5 py-1.5 type-footnote"
                  >
                    <span className="shrink-0 font-mono tabular-nums text-tertiary">{timeText}</span>
                    <span className="shrink-0 font-medium text-muted-foreground">{entry.actor}</span>
                    <span className="min-w-0 flex-1 text-foreground/90">{entry.summary}</span>
                  </div>
                )
              })}
            </div>
          )}
        </section>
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
    if (isSteveGoal(todo)) {
      return <SteveGoalRightOverview key={todo.id} todo={todo} />
    }
    const excerpt = todo.sources?.find((s) => s.excerpt)?.excerpt || todo.due_quote || ""
    return (
      <ScrollPane testAttr={{ "data-chat-right-panel": "overview" }}>
        <div className="flex flex-col gap-4 px-4 pb-6 pt-4">
          <div className="flex flex-col gap-1.5" data-chat-right-summary>
            <div className="flex items-start justify-between gap-2">
              <h2 className="type-headline text-foreground">{todo.text}</h2>
              <div className="flex shrink-0 items-center gap-1">
                <Badge tone={todo.state === "done" ? "success" : "info"} size="sm">
                  {todo.origin.kind !== "requested" || todo.origin.by !== "owner"
                    ? inferredTodoBadgeLabel(t, todo.inferred_kind, todo.origin)
                    : t("pages:chatRight.todoMeta")}
                </Badge>
                {todo.state === "open" && todo.origin.kind === "inferred" && (
                  <Button
                    type="button"
                    size="icon-sm"
                    variant="ghost"
                    className="size-7 text-muted-foreground hover:text-destructive"
                    aria-label={t("todos:action.removeInferred")}
                    title={t("todos:action.removeInferred")}
                    data-todo-remove={todo.id}
                    onClick={() => void dropNotMine(todo)}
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
          {(excerpt || todo.source_link || (todo.sources?.length ?? 0) > 0) && (
            <section className="flex flex-col gap-2">
              <SectionLabel>{t("pages:chatRight.section.origin")}</SectionLabel>
              {excerpt && (
                <div className="rounded-xl bg-muted/60 px-3.5 py-2.5 type-callout whitespace-pre-wrap text-foreground/90">
                  {excerpt}
                </div>
              )}
              {(() => {
                const href = safeTodoLink(todo.source_link)
                if (!href) return null
                const external = isExternalTodoLink(href)
                return (
                  <div className="type-footnote text-muted-foreground">
                    <a
                      href={href}
                      target={external ? "_blank" : undefined}
                      rel={external ? "noopener noreferrer" : undefined}
                      className="inline-flex items-center gap-1 hover:text-foreground hover:underline"
                      data-todo-source-link
                    >
                      <span>{todo.source_link_label?.trim() || href}</span>
                      {external && <ExternalLinkIcon className="size-3" aria-hidden />}
                    </a>
                  </div>
                )
              })()}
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

function checklistTimeText(time: TodayChecklistTime, t: ReturnType<typeof useT>): string {
  switch (time.kind) {
    case "overdue":
      return time.dueDay
        ? monthDayShort(dateForName(time.dueDay), "UTC")
        : t("pages:chatRight.today.overdue")
    case "all_day":
      return t("pages:chatRight.today.allDay")
    case "range":
      return `${time.startHm}–${time.endHm}`
    case "by_time":
      return t("pages:chatRight.today.dueBy", { time: time.hm })
    case "today":
      return t("pages:chatRight.today.dueToday")
  }
}

function TodayChecklistItemRow({
  row,
  onFirstAction,
}: {
  row: TodayChecklistRow
  onFirstAction?: () => void
}) {
  const t = useT()
  const timeText = checklistTimeText(row.time, t)

  if (row.kind === "meeting") {
    const titleTip = row.location
      ? `${row.title} · ${timeText} · ${row.location}`
      : `${row.title} · ${timeText}`
    return (
      <div
        data-chat-right-today-event={row.entityId}
        title={titleTip}
        className="grid grid-cols-[16px_minmax(0,1fr)_auto] items-center gap-x-2 rounded-lg px-2 py-[5px] transition-colors hover:bg-sidebar-accent/50"
      >
        <span className="flex h-5 items-center justify-center" aria-hidden>
          <span className="h-3.5 w-[3px] rounded-full bg-foreground/45" />
        </span>
        <span className="block min-w-0">
          <span className="flex min-w-0 items-baseline gap-2" data-chat-right-event-row>
            <span
              data-chat-right-event-time
              className="shrink-0 font-mono type-footnote tabular-nums text-muted-foreground"
            >
              {timeText}
            </span>
            <span
              data-chat-right-event-title
              className="min-w-0 flex-1 truncate type-callout font-medium text-foreground"
            >
              {row.title}
            </span>
          </span>
          {row.location && (
            <span className="flex min-w-0 items-center gap-1 type-footnote text-muted-foreground">
              <MapPinIcon className="size-3 shrink-0 text-tertiary" aria-hidden />
              <span className="truncate">{row.location}</span>
            </span>
          )}
        </span>
        <ActorTag actor={row.actor} />
      </div>
    )
  }

  const todo = row.todo
  const hasMeta = row.isInferred || row.sourceLabel || row.sourceHref || row.sourceAccount || row.goalTitle
  return (
    <div
      data-chat-right-today-todo={row.entityId}
      data-overdue={row.late ? "true" : undefined}
      className="grid grid-cols-[16px_minmax(0,1fr)_auto] items-center gap-x-2 rounded-lg px-2 py-[5px] transition-colors hover:bg-sidebar-accent/50"
    >
      <span className="flex h-5 items-center justify-center">
        {todo && (
          <TodoCheckButton
            inferred={row.isInferred}
            ariaLabel={t("pages:chatTodos.markDone")}
            onClick={() => {
              onFirstAction?.()
              void complete(todo, true)
            }}
            testAttr={{ "data-chat-right-todo-complete": row.entityId }}
          />
        )}
      </span>
      <span className="flex min-w-0 items-baseline gap-2">
        <span
          className={cn(
            "shrink-0 font-mono type-footnote tabular-nums",
            row.late ? "font-medium text-attention" : "text-muted-foreground",
          )}
        >
          {timeText}
        </span>
        <a
          href={`#/todos/${row.entityId}`}
          onClick={() => onFirstAction?.()}
          className="min-w-0 flex-1 truncate type-callout font-medium text-foreground hover:underline focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
        >
          {row.title}
        </a>
      </span>
      <ActorTag actor={row.actor} />

      {hasMeta && (
        <>
          <span aria-hidden />
          <span className="flex min-w-0 items-center gap-1 type-footnote text-muted-foreground">
            {row.isInferred && (
              <span className="shrink-0 font-medium text-muted-foreground" data-chat-todo-inferred>
                {t("pages:chatTodos.inferred")}
              </span>
            )}
            {row.isInferred && (row.sourceLabel || row.sourceHref || row.goalTitle) && (
              <span className="shrink-0 text-tertiary/70">·</span>
            )}
            {row.sourceHref ? (
              <a
                href={row.sourceHref}
                onClick={(e) => {
                  e.stopPropagation()
                  onFirstAction?.()
                }}
                data-chat-todo-source-link
                className="min-w-0 truncate hover:text-foreground hover:underline"
              >
                {row.sourceLabel || row.sourceHref}
              </a>
            ) : row.sourceLabel ? (
              <span className="min-w-0 truncate">{row.sourceLabel}</span>
            ) : null}
            <AccountIndicator account={row.sourceAccount} />
            {row.goalTitle && (row.sourceLabel || row.sourceHref) && (
              <span className="shrink-0 text-tertiary/70">·</span>
            )}
            {row.goalTitle && <span className="min-w-0 truncate">{row.goalTitle}</span>}
          </span>
          <span className="flex justify-end pl-1">
            {row.isInferred && todo && (
              <NotMineButton
                todoId={row.entityId}
                onClick={() => {
                  onFirstAction?.()
                  void dropNotMine(todo)
                }}
              />
            )}
          </span>
        </>
      )}
    </div>
  )
}

function TodayRightView({
  open,
  tz,
  onOpenItem,
  todayModel,
  calendarConnected,
  expandedUpcoming,
  onToggleExpandUpcoming,
  onFirstAction,
}: {
  open: boolean
  tz: string
  onOpenItem?: (itemId: string) => void
  todayModel?: TodayChecklistModel
  calendarConnected?: boolean
  expandedUpcoming?: boolean
  onToggleExpandUpcoming?: () => void
  onFirstAction?: () => void
}) {
  const t = useT()
  const currentLang = lang()
  const now = useMinute()
  const wsId = useShellSelector(() => st.workspace?.id ?? null)
  const { noticesRequested } = useRail()
  const userTz = useUserTimezone()?.effective || ""

  const useLifted = todayModel !== undefined
  const [agenda, setAgenda] = useState<Agenda | null>(null)
  const [calError, setCalError] = useState<string | null>(null)
  const [calLoaded, setCalLoaded] = useState(false)
  const [wsTodos, setWsTodos] = useState<Todo[] | null>(null)
  const [localExpanded, setLocalExpanded] = useState(false)

  useEffect(() => {
    setAgenda(null)
    setCalError(null)
    setCalLoaded(false)
    setLocalExpanded(false)
  }, [wsId])

  const effectiveExpanded = expandedUpcoming ?? localExpanded
  const handleToggleUpcoming =
    onToggleExpandUpcoming ?? (() => setLocalExpanded((v) => !v))

  const fallbackModel = useMemo(
    () =>
      buildTodayChecklistModel({
        events: agenda?.events ?? [],
        todos: wsTodos ?? [],
        nowMs: now,
        tz,
        expandedUpcoming: effectiveExpanded,
      }),
    [agenda, wsTodos, now, tz, effectiveExpanded],
  )
  const model = todayModel ?? fallbackModel

  const effectiveCalendarConnected =
    calendarConnected ??
    !(wsId && (Boolean(calError) || (calLoaded && (agenda?.calendars?.length ?? 0) === 0)))

  const todayDateLabel = useMemo(() => {
    try {
      const locale = currentLang === "zh-CN" ? "zh-CN" : "en-US"
      return new Intl.DateTimeFormat(locale, {
        weekday: "short",
        month: "short",
        day: "numeric",
        timeZone: "UTC",
      }).format(dateForName(model.todayDay))
    } catch {
      return ""
    }
  }, [model.todayDay, currentLang])

  const showUpcomingOverflowToggle =
    model.upcomingOverflow > 0 ||
    (effectiveExpanded && model.upcoming.length > TODAY_UPCOMING_MAX)

  return (
    <>
      {!useLifted && wsId && open && (
        <>
          <CalendarRangeReader
            key={wsId}
            from={model.todayDay}
            to={model.tomorrowDay}
            userTz={userTz}
            onAgenda={setAgenda}
            onError={setCalError}
            onLoaded={setCalLoaded}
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
        <a
          href="#/calendar"
          data-chat-right-open-calendar
          onClick={() => onFirstAction?.()}
          className="ml-auto inline-flex shrink-0 items-center gap-0.5 rounded-md px-1.5 py-1 type-footnote text-muted-foreground transition-colors hover:bg-accent hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
        >
          <span>{t("pages:chatRight.today.openCalendar")}</span>
          <ArrowUpRightIcon className="size-3 shrink-0" aria-hidden />
        </a>
      </PanelHead>

      <ScrollPane testAttr={{ "data-chat-right-panel": "today" }}>
        <div className="flex min-w-0 flex-col gap-3 px-2.5 pb-6 pt-2.5">
          {!effectiveCalendarConnected && (
            <div
              className="flex items-center justify-between gap-2 rounded-lg border border-border/60 bg-muted/35 px-3 py-2 type-footnote text-muted-foreground"
              data-chat-right-calendar-disconnected
            >
              <span>{t("pages:chatRight.today.calendarUnavailable")}</span>
              <a
                href="#/integrations"
                onClick={() => onFirstAction?.()}
                className="inline-flex shrink-0 items-center gap-0.5 font-medium text-foreground hover:underline"
              >
                <span>{t("pages:chatRight.today.connectCalendar")}</span>
                <ChevronRightIcon className="size-3" aria-hidden />
              </a>
            </div>
          )}

          {model.overdue.length > 0 && (
            <section className="min-w-0" data-chat-right-overdue>
              <SectionRuleHeader
                label={t("pages:chatRight.today.overdue")}
                count={model.overdue.length}
                collapsible={false}
                stickyBg="bg-sidebar"
              />
              <div className="flex flex-col">
                {model.overdue.map((row) => (
                  <TodayChecklistItemRow
                    key={row.key}
                    row={row}
                    onFirstAction={onFirstAction}
                  />
                ))}
              </div>
            </section>
          )}

          {(effectiveCalendarConnected || model.upcoming.length > 0) && (
            <section className="min-w-0" data-chat-right-upcoming>
              <SectionRuleHeader
                label={t("pages:chatRight.today.upcoming")}
                count={model.upcoming.length > 0 ? model.upcoming.length : undefined}
                collapsible={false}
                stickyBg="bg-sidebar"
              />
              {model.upcoming.length === 0 ? (
                <div
                  data-chat-right-today-empty
                  className="px-2.5 py-2 type-footnote text-muted-foreground"
                >
                  {t("pages:chatRight.today.empty")}
                </div>
              ) : (
                <div className="flex flex-col">
                  {model.visibleUpcoming.map((row) => (
                    <TodayChecklistItemRow
                      key={row.key}
                      row={row}
                      onFirstAction={onFirstAction}
                    />
                  ))}
                  {showUpcomingOverflowToggle && (
                    <button
                      type="button"
                      onClick={handleToggleUpcoming}
                      aria-expanded={effectiveExpanded}
                      data-chat-right-upcoming-overflow
                      className="mt-0.5 flex items-center gap-1 rounded-lg px-2 py-1.5 text-left type-footnote text-muted-foreground transition-colors hover:bg-sidebar-accent hover:text-foreground"
                    >
                      <span>
                        {effectiveExpanded
                          ? t("pages:chatRight.today.showLess")
                          : t("pages:chatRight.today.showMore", { count: model.upcomingOverflow })}
                      </span>
                    </button>
                  )}
                </div>
              )}
            </section>
          )}

          <a
            href="#/calendar"
            data-chat-right-tomorrow
            onClick={() => onFirstAction?.()}
            className="inline-flex items-center gap-1 self-start rounded-md px-2.5 py-1 type-footnote text-tertiary transition-colors hover:text-foreground"
          >
            <span>
              {model.tomorrowCount > 0
                ? t("pages:chatRight.today.tomorrowCount", { count: model.tomorrowCount })
                : t("pages:chatRight.today.tomorrowNone")}
            </span>
            <ChevronRightIcon className="size-3" aria-hidden />
          </a>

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

  const isTodoDetail = target.entityKind === "todo" && !target.itemId
  const todoIsSteveGoal =
    isTodoDetail && Boolean(wsTodos?.find((x) => x.id === target.entityId && isSteveGoal(x)))

  return (
    <>
      {target.entityKind === "todo" && <WorkspaceTodosReader onTodos={setWsTodos} />}
      <MatterRightHeader
        target={target}
        detailItem={detailItem ?? null}
        isTodoDetail={isTodoDetail}
        todoIsSteveGoal={todoIsSteveGoal}
        onSelectTab={onSelectTab}
        onClearTarget={onClearTarget}
        diffSummary={diffSummary}
      />
      {itemId && !detailItem && itemKnown ? (
        <div className="flex flex-1 items-center justify-center p-6 type-callout text-muted-foreground">
          <Spinner className="mr-2 size-4" />
          <span>{t("pages:chatRight.loadingItem")}</span>
        </div>
      ) : !isStandaloneDecision && !isTodoDetail && target.tab === "changes" ? (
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
  todayModel,
  calendarConnected,
  expandedUpcoming,
  onToggleExpandUpcoming,
  onFirstAction,
}: {
  selectedTarget: SelectedChatTarget | null
  onSelectTab: (tab: ChatRightTab) => void
  onClearTarget: () => void
  onOpenItem?: (itemId: string) => void
  tz: string
  todayModel?: TodayChecklistModel
  calendarConnected?: boolean
  expandedUpcoming?: boolean
  onToggleExpandUpcoming?: () => void
  onFirstAction?: () => void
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
      todayModel={todayModel}
      calendarConnected={calendarConnected}
      expandedUpcoming={expandedUpcoming}
      onToggleExpandUpcoming={onToggleExpandUpcoming}
      onFirstAction={onFirstAction}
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
