import {
  ArrowUpRightIcon,
  ChevronDownIcon,
  CircleCheckIcon,
  ExternalLinkIcon,
  EyeIcon,
  FileCodeIcon,
  FileTextIcon,
  GitBranchIcon,
  GitPullRequestIcon,
  MapPinIcon,
  PencilIcon,
  SearchIcon,
  TerminalIcon,
  XIcon,
} from "lucide-react"
import {
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type CSSProperties,
  type ReactNode,
} from "react"
import { cn } from "cn"
import { calendarApi } from "@/api/calendar"
import { browserTz, dateForName, dayIn, hmIn, type Agenda } from "@/calendar/model"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Spinner } from "@/components/ui/spinner"
import { renderUnifiedDiffLines } from "@/components/unified-diff"
import { SubSteps } from "@/components/work-trail"
import { useTranscripts } from "@/data/transcript"
import type { Transcript } from "@/data/transcript-model"
import { itemView, openDecisions, useViewKinds } from "@/data/sync"
import type { ItemGitDiffFile, ItemGitResponse } from "@/gen"
import { lang, useT } from "@/i18n"
import { decisionText } from "@/i18n/decision"
import {
  aggregateSessionFiles,
  getSessionFilePatch,
} from "@/item-workbench/session-files"

type SessionFileSummary = ReturnType<typeof aggregateSessionFiles>[number]
import { useItemGit, useItemGitDiff } from "@/item-workbench/state"
import { isEditableKeyboardTarget } from "@/lib/keyboard"
import { reducedMotion } from "@/lib/motion"
import {
  botName,
  getSession,
  itemDisplayStatus,
  st,
  useHubEvents,
  useItemDetail,
  useShellSelector,
  useStore,
  useUserTimezone,
  type Item,
  type Sess,
} from "@/store"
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
import { ChatRailSheet, toggleRail, useRail } from "@/chat2"
import type { ChatTodoRow } from "./chat-todos-model"
import {
  ACTION_ROW_GAP_PX,
  ACTION_ROW_HEIGHT_PX,
  MAX_VISIBLE_ACTIONS,
  MIN_VISIBLE_ACTIONS,
  TIMELINE_HOUR_HEIGHT_PX,
  buildTodayTimelineModel,
  computeVisibleActionCount,
  extractItemOrigin,
  extractItemPr,
  extractRecentActions,
  normalizeItemTimeline,
  splitUnifiedDiffHunks,
  summarizeFoldedHunks,
  type ChatRightTab,
  type DiffHunk,
  type ItemPrSummary,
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
  if (target.entityKind === "session") return `#/sessions/${target.entityId}`
  return "#/inbox"
}

function actionIconFor(kind: string): ReactNode {
  const cls = "size-3.5 shrink-0 text-muted-foreground"
  switch (kind) {
    case "edit":
      return <PencilIcon className={cls} strokeWidth={1.75} aria-hidden />
    case "run":
      return <TerminalIcon className={cls} strokeWidth={1.75} aria-hidden />
    case "search":
      return <SearchIcon className={cls} strokeWidth={1.75} aria-hidden />
    case "read":
      return <EyeIcon className={cls} strokeWidth={1.75} aria-hidden />
    default:
      return <FileCodeIcon className={cls} strokeWidth={1.75} aria-hidden />
  }
}

function ciTone(ci: ItemPrSummary["ciStatus"]) {
  if (ci === "passed") return "success" as const
  if (ci === "running") return "info" as const
  if (ci === "failed") return "danger" as const
  return "neutral" as const
}

function ciText(t: ReturnType<typeof useT>, pr: ItemPrSummary): string {
  if (pr.ciStatus === "passed") return t("pages:chatRight.ciPassed")
  if (pr.ciStatus === "running") return t("pages:chatRight.ciRunning")
  if (pr.ciStatus === "failed") return t("pages:chatRight.ciFailed")
  return pr.statusLabel || ""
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
  onSelectTab,
  onClearTarget,
}: {
  target: SelectedChatTarget
  onSelectTab: (tab: ChatRightTab) => void
  onClearTarget: () => void
}) {
  const t = useT()
  return (
    <div
      className="flex h-13 shrink-0 items-center gap-2 border-b border-sidebar-border px-4"
      data-chat-right-header
    >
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
      <div className="ml-auto flex shrink-0 items-center gap-1">
        <Button
          variant="ghost"
          size="icon-sm"
          className="text-muted-foreground hover:text-foreground"
          aria-label={t("pages:chatRight.openDetail")}
          onClick={() => go(detailHrefOf(target))}
          data-chat-right-open-detail
        >
          <ArrowUpRightIcon />
        </Button>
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

function PrPillCard({ pr }: { pr: ItemPrSummary }) {
  const t = useT()
  const label = ciText(t, pr)
  return (
    <div
      className="flex items-center gap-2 rounded-xl border border-border/70 bg-card px-3 py-2 shadow-[var(--lift)]"
      data-chat-right-pr={pr.number}
    >
      <GitPullRequestIcon className="size-3.5 shrink-0 text-blue" strokeWidth={1.75} aria-hidden />
      <div className="min-w-0 flex-1">
        <div className="truncate type-callout font-medium text-foreground">
          {t("pages:chatRight.prTitle", { number: pr.number, title: pr.title })}
        </div>
      </div>
      {label && (
        <Badge tone={ciTone(pr.ciStatus)} size="sm">
          {label}
        </Badge>
      )}
      {pr.url && (
        <Button
          variant="ghost"
          size="icon-sm"
          className="size-6 shrink-0 text-muted-foreground"
          aria-label={pr.url}
          onClick={() => window.open(pr.url, "_blank", "noopener,noreferrer")}
        >
          <ExternalLinkIcon className="size-3.5" />
        </Button>
      )}
    </div>
  )
}

function RecentActionsSection({
  actions,
  scrollEl,
  layoutKey,
}: {
  actions: RecentAction[]
  scrollEl: HTMLDivElement | null
  layoutKey?: string
}) {
  const t = useT()
  const listAnchorRef = useRef<HTMLDivElement>(null)
  const [expanded, setExpanded] = useState(false)
  const [visibleLimit, setVisibleLimit] = useState(() =>
    computeVisibleActionCount(0, actions.length),
  )

  useEffect(() => {
    setExpanded(false)
  }, [actions.length, layoutKey])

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

  return (
    <section className="min-w-0" data-chat-right-section="actions">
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
          <Blank className="px-3 py-2.5 type-footnote">
            {t("pages:chatRight.noActions")}
          </Blank>
        ) : (
          shown.map((a) => (
            <div
              key={a.id}
              className="flex h-6 min-w-0 items-center gap-2 rounded-md px-1.5 type-footnote"
              data-chat-right-action-item={a.id}
            >
              {a.live ? (
                <Spinner className="size-3.5 shrink-0 text-blue" />
              ) : (
                actionIconFor(a.kind)
              )}
              <span
                className={cn(
                  "shrink-0 font-medium",
                  a.failed ? "text-destructive" : "text-foreground/90",
                )}
              >
                {a.verb}
              </span>
              {a.target && (
                <span
                  className="min-w-0 flex-1 truncate font-mono text-muted-foreground"
                  title={a.target}
                >
                  {a.target}
                </span>
              )}
              {a.delta && (
                <span className="shrink-0 font-mono tabular-nums text-tertiary">
                  {a.delta}
                </span>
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
  onSelectTab,
}: {
  target: SelectedChatTarget
  item: Item
  onSelectTab: (tab: ChatRightTab) => void
}) {
  const t = useT()
  useStore()
  const [scrollEl, setScrollEl] = useState<HTMLDivElement | null>(null)

  const sessionKey = item.ss.join(",")
  const sessionIds = useMemo(() => (sessionKey ? sessionKey.split(",") : []), [sessionKey])
  const latestSession = sessionIds.at(-1)
  const loadIds = useMemo(() => (latestSession ? [latestSession] : []), [latestSession])
  const transcripts = useTranscripts(sessionIds, loadIds)
  const gitQuery = useItemGit(item.id, `${item.updated}:${sessionKey}`, true)
  const git = gitQuery.data ?? null
  const userTz = useUserTimezone()?.effective || browserTz()
  const branch = git?.branch ?? item.branch ?? null

  const projectName = useShellSelector(
    () => (item.project ? st.projects.find((p) => p.id === item.project)?.name ?? null : null),
  )
  const bot = item.b ? botName(item.b) : null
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
        goals: item.goals,
        timeline: timelineEntries,
      }),
    [item.thread?.origin_msg, item.goals, timelineEntries, messages],
  )

  const pr = useMemo(
    () => extractItemPr({ outs: item.outs, rel: item.rel }),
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

  const nonPrOutputs = useMemo(
    () =>
      item.outs.filter(
        ([kind, , loc]) =>
          kind !== "pr" && !(loc && /github\.com\/[^/\s]+\/[^/\s]+\/pull\/\d+/i.test(loc)),
      ),
    [item.outs],
  )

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

  const decision =
    target.entityKind === "decision"
      ? openDecisions().find((d) => d.id === target.entityId) ?? item.wait
      : item.wait
  const decisionQuestion = decision
    ? "q" in decision
      ? decision.q
      : decisionText(decision.question)
    : ""

  const metaParts = [item.id, projectName, bot].filter(Boolean)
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
      <div className="flex min-w-0 flex-col gap-5 px-4 pb-6 pt-4">
        {/* Title & Status */}
        <div className="flex min-w-0 flex-col gap-1.5" data-chat-right-summary>
          <div className="flex items-start justify-between gap-2">
            <h2 className="min-w-0 flex-1 type-headline break-words text-foreground">
              {item.t}
            </h2>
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
          {decisionQuestion && (
            <div className="mt-1 rounded-xl bg-attention/10 px-3 py-2 type-footnote text-foreground">
              <div className="font-medium text-attention">{t("pages:chatRight.decideMeta")}</div>
              <div className="mt-0.5 break-words">{decisionQuestion}</div>
            </div>
          )}
        </div>

        {/* 1. 进度 */}
        <section className="min-w-0" data-chat-right-section="progress">
          <SectionLabel>{t("pages:chatRight.section.progress")}</SectionLabel>
          {planSteps.length > 0 ? (
            <SubSteps steps={planSteps} live={item.st === "run"} />
          ) : item.progress.trim() ? (
            <div className="rounded-xl bg-muted/60 px-3.5 py-2.5 type-callout text-foreground">
              {item.progress}
            </div>
          ) : (
            <Blank className="px-3 py-2.5 type-footnote">
              {t("pages:chatRight.noProgress")}
            </Blank>
          )}
        </section>

        {/* 2. 起因 */}
        <section className="min-w-0" data-chat-right-section="origin">
          <SectionLabel>{t("pages:chatRight.section.origin")}</SectionLabel>
          {origin ? (
            <div className="rounded-xl bg-muted/60 px-3.5 py-2.5 type-callout break-words text-foreground/90">
              {originMeta && (
                <div
                  className="mb-1 type-footnote tabular-nums text-muted-foreground"
                  data-chat-right-origin-meta
                >
                  {originMeta}
                </div>
              )}
              <div>{origin.text}</div>
            </div>
          ) : (
            <Blank className="px-3 py-2.5 type-footnote">
              {t("pages:chatRight.noOrigin")}
            </Blank>
          )}
        </section>

        {/* 3. 产出 */}
        <section className="min-w-0" data-chat-right-section="outputs">
          <SectionLabel>{t("pages:chatRight.section.outputs")}</SectionLabel>
          {!branch && !pr && totalFiles === 0 && nonPrOutputs.length === 0 ? (
            <Blank className="px-3 py-2.5 type-footnote">
              {t("pages:chatRight.noOutputs")}
            </Blank>
          ) : (
            <div className="flex flex-col gap-2">
              {branch && (
                <div
                  className="flex min-w-0 items-center gap-2 rounded-xl border border-border/70 bg-card px-3 py-2 shadow-[var(--lift)]"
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
              {pr && <PrPillCard pr={pr} />}
              {totalFiles > 0 && (
                <button
                  type="button"
                  onClick={() => onSelectTab("changes")}
                  data-chat-right-open-changes
                  className="flex w-full items-center gap-2 rounded-xl border border-border/70 bg-card px-3 py-2 text-left shadow-[var(--lift)] transition-colors hover:bg-accent/50 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
                >
                  <FileCodeIcon
                    className="size-3.5 shrink-0 text-muted-foreground"
                    strokeWidth={1.75}
                    aria-hidden
                  />
                  <span className="min-w-0 flex-1 type-callout font-medium text-foreground">
                    {t("pages:chatRight.filesChanged", { count: totalFiles })}
                  </span>
                  <span className="font-mono type-footnote tabular-nums">
                    <span className="text-success">+{totalAdded}</span>{" "}
                    <span className="text-destructive">
                      {"\u2212"}
                      {totalRemoved}
                    </span>
                  </span>
                </button>
              )}
              {nonPrOutputs.map(([kind, title, location, artId]) => (
                <button
                  key={artId || `${kind}-${title}`}
                  type="button"
                  onClick={() => {
                    if (location && /^https?:\/\//i.test(location)) {
                      window.open(location, "_blank", "noopener,noreferrer")
                    } else {
                      go(`#/items/${item.id}`)
                    }
                  }}
                  className="flex w-full items-center gap-2 rounded-lg bg-muted/50 px-3 py-1.5 text-left type-footnote transition-colors hover:bg-muted focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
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
              ))}
            </div>
          )}
        </section>

        {/* 4. 最近动作 */}
        <RecentActionsSection
          actions={recentActions}
          scrollEl={scrollEl}
          layoutKey={`${item.id}:${planSteps.length}:${Boolean(origin)}:${Boolean(pr)}:${totalFiles}:${nonPrOutputs.length}:${Boolean(decisionQuestion)}`}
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
  const [scrollEl, setScrollEl] = useState<HTMLDivElement | null>(null)

  const session = target.entityKind === "session" ? getSession(target.entityId) : undefined
  const todo =
    target.entityKind === "todo" ? todos?.find((x) => x.id === target.entityId) : undefined
  const orphanDecision =
    target.entityKind === "decision"
      ? openDecisions().find((d) => d.id === target.entityId)
      : undefined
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
              <Badge tone={todo.state === "done" ? "success" : "info"} size="sm">
                {t("pages:chatRight.todoMeta")}
              </Badge>
            </div>
            {todo.matter?.title && (
              <div className="type-footnote text-muted-foreground">{todo.matter.title}</div>
            )}
          </div>
          {excerpt && (
            <section>
              <SectionLabel>{t("pages:chatRight.section.origin")}</SectionLabel>
              <div className="rounded-xl bg-muted/60 px-3.5 py-2.5 type-callout whitespace-pre-wrap text-foreground/90">
                {excerpt}
              </div>
            </section>
          )}
        </div>
      </ScrollPane>
    )
  }

  if (orphanDecision) {
    const q = decisionText(orphanDecision.question)
    return (
      <ScrollPane testAttr={{ "data-chat-right-panel": "overview" }}>
        <div className="flex flex-col gap-4 px-4 pb-6 pt-4">
          <div className="flex flex-col gap-1.5" data-chat-right-summary>
            <div className="flex items-start justify-between gap-2">
              <h2 className="min-w-0 flex-1 type-headline break-words text-foreground">
                {q || orphanDecision.id}
              </h2>
              <Badge tone="warning" size="sm">
                {t("pages:chatRight.decideMeta")}
              </Badge>
            </div>
            {orphanDecision.draft && (
              <section className="mt-2">
                <SectionLabel>{t("pages:chatRight.section.outputs")}</SectionLabel>
                <div className="rounded-xl bg-muted/60 px-3.5 py-2.5 type-callout whitespace-pre-wrap text-foreground/90">
                  {orphanDecision.draft}
                </div>
              </section>
            )}
          </div>
        </div>
      </ScrollPane>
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
          <RecentActionsSection actions={actions} scrollEl={scrollEl} />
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
  cardRef,
}: {
  itemId: string | null
  file: ItemGitDiffFile | SessionFileSummary
  head?: string | null
  gitStatus?: ItemGitResponse["status"] | null
  sessionIds: string[]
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
    enabled: canTryLive && !isBinary,
  })
  const diff = diffQuery.data ?? null
  const transcriptPatch = useMemo(
    () => getSessionFilePatch(sessionIds, path),
    [path, sessionIds],
  )

  return (
    <article
      ref={cardRef}
      className="overflow-clip rounded-xl border border-border/70 bg-card shadow-[var(--lift)]"
      data-chat-right-diff-card={path}
    >
      <header
        className="sticky top-0 z-10 flex items-center gap-2 border-b border-border/60 bg-card/95 px-3 py-2 backdrop-blur-sm"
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
        <span className="shrink-0 font-mono type-footnote tabular-nums">
          <span className="text-success">+{file.added}</span>{" "}
          <span className="text-destructive">
            {"\u2212"}
            {file.removed}
          </span>
        </span>
      </header>

      {isBinary || diff?.binary ? (
        <div className="px-3 py-2 type-footnote text-muted-foreground">
          {t("pages:chatRight.diffBinary")}
        </div>
      ) : canTryLive && diffQuery.loading && !diff ? (
        <div className="flex items-center gap-2 px-3 py-3 type-footnote text-muted-foreground">
          <Spinner className="size-3.5" />
          <span>{t("pages:chatRight.diffLoading")}</span>
        </div>
      ) : diff?.status === "ready" ? (
        <div>
          {diff.truncated && (
            <div className="bg-attention/10 px-3 py-1.5 type-footnote text-attention">
              {t("pages:chatRight.diffTruncated")}
            </div>
          )}
          <HunkedDiffContent path={path} patch={diff.patch} />
        </div>
      ) : transcriptPatch ? (
        <div>
          <div className="bg-muted/55 px-3 py-1.5 type-footnote text-muted-foreground">
            {t("pages:chatRight.diffTranscriptFallback")}
          </div>
          <HunkedDiffContent path={path} patch={transcriptPatch} />
        </div>
      ) : (
        <div className="px-3 py-2 type-footnote text-muted-foreground">
          {t("pages:chatRight.diffEmpty")}
        </div>
      )}
    </article>
  )
}

function ItemChangesView({
  item,
  sessionIds,
}: {
  item: Item | null
  sessionIds: string[]
}) {
  const t = useT()
  const sessionKey = sessionIds.join(",")
  const gitQuery = useItemGit(
    item?.id ?? null,
    item ? `${item.updated}:${sessionKey}` : undefined,
    !!item,
  )
  const git = gitQuery.data ?? null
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

  const branch = git?.branch ?? item?.branch ?? null
  const pr = useMemo(
    () => (item ? extractItemPr({ outs: item.outs, rel: item.rel }) : null),
    [item],
  )
  const totalAdded =
    git?.status === "ready" ? git.total_added : files.reduce((s, f) => s + f.added, 0)
  const totalRemoved =
    git?.status === "ready" ? git.total_removed : files.reduce((s, f) => s + f.removed, 0)

  const cardRefs = useRef(new Map<string, HTMLElement>())

  const scrollToFile = (path: string) => {
    const el = cardRefs.current.get(path)
    if (!el) return
    el.scrollIntoView({
      behavior: reducedMotion() ? "auto" : "smooth",
      block: "start",
    })
  }

  return (
    <ScrollPane testAttr={{ "data-chat-right-panel": "changes" }}>
      <div className="flex min-w-0 flex-col gap-3.5 px-4 pb-6 pt-3">
        {(branch || pr || files.length > 0) && (
          <div
            className="flex flex-col gap-2 rounded-xl bg-muted/50 px-3 py-2.5"
            data-chat-right-diff-summary
          >
            <div className="flex flex-wrap items-center gap-2">
              {branch && (
                <span className="inline-flex min-w-0 items-center gap-1 font-mono type-footnote text-foreground">
                  <GitBranchIcon
                    className="size-3.5 shrink-0 text-muted-foreground"
                    strokeWidth={1.75}
                    aria-hidden
                  />
                  <span className="truncate">{branch}</span>
                </span>
              )}
              <span className="ml-auto font-mono type-footnote tabular-nums">
                {t("pages:chatRight.filesChanged", { count: files.length })} ·{" "}
                <span className="text-success">+{totalAdded}</span>{" "}
                <span className="text-destructive">
                  {"\u2212"}
                  {totalRemoved}
                </span>
              </span>
            </div>
            {pr && <PrPillCard pr={pr} />}
          </div>
        )}

        {files.length === 0 ? (
          <Blank className="px-3.5 py-4 type-callout">
            {t("pages:chatRight.noChanges")}
          </Blank>
        ) : (
          <>
            <div
              className="flex flex-col gap-0.5 rounded-xl bg-muted/40 p-1"
              data-chat-right-diff-files
            >
              {files.map((f) => (
                <button
                  key={f.path}
                  type="button"
                  onClick={() => scrollToFile(f.path)}
                  data-chat-right-file-jump={f.path}
                  className="flex min-w-0 items-center gap-2 rounded-lg px-2.5 py-1 text-left transition-colors hover:bg-accent focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
                >
                  <span className="min-w-0 flex-1 truncate font-mono type-footnote text-foreground">
                    {f.path}
                  </span>
                  <span className="shrink-0 font-mono type-footnote tabular-nums">
                    <span className="text-success">+{f.added}</span>{" "}
                    <span className="text-destructive">
                      {"\u2212"}
                      {f.removed}
                    </span>
                  </span>
                </button>
              ))}
            </div>

            <div className="flex flex-col gap-3" data-chat-right-diff-cards>
              {files.map((f) => (
                <DiffFileCard
                  key={`${item?.id ?? "s"}:${f.path}`}
                  itemId={item?.id ?? null}
                  file={f}
                  head={git?.head ?? null}
                  gitStatus={git?.status ?? null}
                  sessionIds={sessionIds}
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
  onSelectRow,
  doneRows,
}: {
  open: boolean
  onSelectRow: (row: ChatTodoRow) => void
  doneRows: readonly ChatTodoRow[]
}) {
  const t = useT()
  const currentLang = lang()
  const now = useMinute()
  const wsId = useShellSelector(() => st.workspace?.id ?? null)
  const userTz = useUserTimezone()?.effective || ""

  const [agenda, setAgenda] = useState<Agenda | null>(null)
  const [calError, setCalError] = useState<string | null>(null)
  const [wsTodos, setWsTodos] = useState<Todo[] | null>(null)
  const nowTz = agenda?.range?.tz || userTz || browserTz()

  const preModel = useMemo(
    () =>
      buildTodayTimelineModel({
        events: agenda?.events ?? [],
        todos: wsTodos ?? [],
        doneRows,
        nowMs: now,
        tz: nowTz,
      }),
    [agenda, wsTodos, doneRows, now, nowTz],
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

  const startMin = preModel.startHour * 60
  const totalHeightPx = preModel.hours.length * TIMELINE_HOUR_HEIGHT_PX
  const pxPerMin = TIMELINE_HOUR_HEIGHT_PX / 60

  return (
    <>
      {wsId && open && (
        <>
          <CalendarRangeReader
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
        <span className="ml-1 truncate type-footnote text-muted-foreground tabular-nums">
          {t("pages:chatRight.today.meetingCount", {
            count: preModel.timedEvents.length + preModel.allDayEvents.length,
          })}
          {preModel.doneMarkers.length > 0 &&
            ` · ${t("pages:chatRight.today.doneCount", { count: preModel.doneMarkers.length })}`}
        </span>
      </PanelHead>

      <ScrollPane testAttr={{ "data-chat-right-panel": "today" }}>
        <div className="flex min-w-0 flex-col gap-5 px-4 pb-6 pt-3">
          {calError && (
            <div className="rounded-lg bg-muted/60 px-3 py-1.5 type-footnote text-muted-foreground">
              {t("pages:chatRight.today.calendarUnavailable")}
            </div>
          )}

          {preModel.allDayEvents.length > 0 && (
            <div className="flex flex-col gap-1" data-chat-right-today-allday>
              {preModel.allDayEvents.map((e, idx) => (
                <div
                  key={e.id}
                  className="flex items-center gap-2 rounded-lg bg-card px-2.5 py-1.5 type-footnote shadow-[var(--lift)]"
                >
                  <span
                    className="h-3 w-1 shrink-0 rounded-full"
                    style={{
                      backgroundColor:
                        preModel.timedEvents[0]?.color ?? `var(--series-${(idx % 5) + 1})`,
                    }}
                    aria-hidden
                  />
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

          {/* Day Timeline */}
          <section className="min-w-0" data-chat-right-today-timeline>
            <div
              className="relative mt-1.5 mb-2 select-none"
              style={{ height: `${totalHeightPx}px` }}
            >
              {/* Hourly hairlines + time gutter */}
              {preModel.hours.map((hour, idx) => {
                const topPx = idx * TIMELINE_HOUR_HEIGHT_PX
                return (
                  <div
                    key={hour}
                    className="pointer-events-none absolute inset-x-0 flex items-start"
                    style={{
                      top: `${topPx}px`,
                      height: `${TIMELINE_HOUR_HEIGHT_PX}px`,
                    }}
                  >
                    <span className="w-11 shrink-0 -translate-y-2 pr-2 text-right font-mono type-footnote tabular-nums text-tertiary">
                      {`${String(hour).padStart(2, "0")}:00`}
                    </span>
                    <div className="flex-1 border-t border-border/55" />
                  </div>
                )
              })}
              {/* Closing hour tick at end of timeline */}
              <div
                className="pointer-events-none absolute inset-x-0 flex items-start"
                style={{ top: `${totalHeightPx}px` }}
              >
                <span className="w-11 shrink-0 -translate-y-2 pr-2 text-right font-mono type-footnote tabular-nums text-tertiary">
                  {`${String(preModel.endHour).padStart(2, "0")}:00`}
                </span>
                <div className="flex-1 border-t border-border/55" />
              </div>

              {/* Event + marker column */}
              <div className="absolute inset-y-0 left-11 right-0">
                {/* Meetings */}
                {preModel.timedEvents.map((ev) => {
                  const topPx = (ev.topMin - startMin) * pxPerMin
                  const heightPx = Math.max(22, (ev.bottomMin - ev.topMin) * pxPerMin)
                  const widthPct = (ev.span / ev.cols) * 100
                  const leftPct = (ev.col / ev.cols) * 100
                  const hasDoneNear = preModel.doneMarkers.some(
                    (m) =>
                      m.slotMinutes >= ev.topMin - 12 &&
                      m.slotMinutes <= ev.bottomMin + 6,
                  )
                  const effectiveWidthPct = hasDoneNear ? Math.min(widthPct, 62) : widthPct
                  return (
                    <div
                      key={ev.id}
                      data-chat-right-today-event={ev.id}
                      data-status={ev.status}
                      className={cn(
                        "absolute flex flex-col justify-center overflow-hidden rounded-lg border border-border/60 bg-card px-2 py-1 shadow-[var(--lift)]",
                        ev.status === "past" && "opacity-55",
                        ev.status === "current" &&
                          "border-blue/50 bg-blue/[0.06] ring-1 ring-blue/25",
                      )}
                      style={{
                        top: `${topPx}px`,
                        height: `${heightPx}px`,
                        left: `${leftPct}%`,
                        width: `calc(${effectiveWidthPct}% - 4px)`,
                        borderLeftWidth: "3px",
                        borderLeftColor: ev.color,
                      }}
                    >
                      <div className="truncate type-footnote font-medium text-foreground">
                        {ev.title}
                      </div>
                      {heightPx >= 34 && (
                        <div className="flex items-center gap-1.5 truncate type-label text-muted-foreground tabular-nums">
                          <span>{`${ev.startHm}–${ev.endHm}`}</span>
                          {ev.location && (
                            <span className="inline-flex min-w-0 items-center gap-0.5 truncate">
                              <MapPinIcon className="size-2.5 shrink-0" aria-hidden />
                              <span className="truncate">{ev.location}</span>
                            </span>
                          )}
                        </div>
                      )}
                    </div>
                  )
                })}

                {/* Steve completed markers at completion timestamps */}
                {preModel.doneMarkers.map((m) => {
                  const topPx = (m.slotMinutes - startMin) * pxPerMin
                  const hasEventNear = preModel.timedEvents.some(
                    (ev) =>
                      m.slotMinutes >= ev.topMin - 12 &&
                      m.slotMinutes <= ev.bottomMin + 6,
                  )
                  return (
                    <button
                      key={m.key}
                      type="button"
                      onClick={() => onSelectRow(m.row)}
                      data-chat-right-done-marker={m.key}
                      className={cn(
                        "absolute z-10 flex -translate-y-1/2 items-center gap-1.5 rounded-full border border-success/35 bg-background/95 px-2.5 py-0.5 type-label text-foreground shadow-xs transition-colors hover:border-success hover:bg-accent focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring",
                        hasEventNear
                          ? cn("right-0 max-w-[180px]", m.lane === 1 && "right-16")
                          : "left-0 max-w-full",
                      )}
                      style={{ top: `${topPx}px` }}
                      title={`${m.hm} ${m.title}`}
                    >
                      <CircleCheckIcon
                        className="size-3 shrink-0 text-success"
                        strokeWidth={2}
                        aria-hidden
                      />
                      <span className="shrink-0 font-mono tabular-nums text-success">
                        {t("pages:chatRight.today.doneAt", { time: m.hm })}
                      </span>
                      <span className="min-w-0 truncate text-muted-foreground">
                        {m.title}
                      </span>
                    </button>
                  )
                })}

              </div>

              {/* Red Now indicator line across gutter & timeline */}
              {preModel.showNowLine && (
                <div
                  className="pointer-events-none absolute inset-x-0 z-20 flex -translate-y-1/2 items-center"
                  style={{
                    top: `${(preModel.nowMinutes - startMin) * pxPerMin}px`,
                  }}
                  aria-label={t("pages:chatRight.today.now")}
                  data-chat-right-now-line
                >
                  <span className="w-11 shrink-0 bg-sidebar pr-2 text-right font-mono type-label font-medium tabular-nums text-destructive">
                    {hmIn(now, nowTz)}
                  </span>
                  <span
                    className="-ml-1 size-2 shrink-0 rounded-full bg-destructive"
                    aria-hidden
                  />
                  <div className="h-[1.5px] flex-1 bg-destructive" />
                </div>
              )}
            </div>

            {preModel.timedEvents.length === 0 &&
              preModel.allDayEvents.length === 0 &&
              preModel.doneMarkers.length === 0 &&
              !calError && (
                <Blank className="mt-2 px-3 py-2.5 type-footnote">
                  {t("pages:chatRight.today.noEvents")}
                </Blank>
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
              <Blank className="px-3 py-2.5 type-footnote">
                {t("pages:chatRight.today.tomorrowEmpty")}
              </Blank>
            ) : (
              <div className="flex flex-col gap-1.5">
                {preModel.tomorrowEntries.map((entry) => (
                  <div
                    key={entry.key}
                    data-chat-right-tomorrow-entry={entry.key}
                    className="flex min-w-0 items-center gap-2 rounded-lg border border-border/60 bg-card px-2.5 py-1.5 shadow-[var(--lift)]"
                  >
                    {entry.kind === "meeting" ? (
                      <span className="size-1.5 shrink-0 rounded-full bg-blue" aria-hidden />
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
                    {entry.kind === "todo" && (
                      <span className="shrink-0 rounded bg-muted px-1.5 py-0.5 type-label text-muted-foreground">
                        {t("pages:chatRight.today.dueTag")}
                      </span>
                    )}
                  </div>
                ))}
              </div>
            )}
          </section>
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

  return (
    <>
      {target.entityKind === "todo" && <WorkspaceTodosReader onTodos={setWsTodos} />}
      <MatterRightHeader
        target={target}
        onSelectTab={onSelectTab}
        onClearTarget={onClearTarget}
      />
      {itemId && !detailItem && itemKnown ? (
        <div className="flex flex-1 items-center justify-center p-6 type-callout text-muted-foreground">
          <Spinner className="mr-2 size-4" />
          <span>{t("pages:chatRight.loadingItem")}</span>
        </div>
      ) : target.tab === "changes" ? (
        <ItemChangesView key={detailItem?.id ?? target.key} item={detailItem ?? null} sessionIds={sessionIds} />
      ) : detailItem ? (
        <ItemOverviewView key={detailItem.id} target={target} item={detailItem} onSelectTab={onSelectTab} />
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
  onSelectRow,
  doneTodayRows,
}: {
  selectedTarget: SelectedChatTarget | null
  onSelectTab: (tab: ChatRightTab) => void
  onClearTarget: () => void
  onSelectRow: (row: ChatTodoRow) => void
  doneTodayRows: readonly ChatTodoRow[]
}) {
  const t = useT()
  const { railOpen } = useRail()
  const isWide = useMedia("(min-width: 1024px)")
  const isXl = useMedia("(min-width: 1280px)")

  useEffect(() => {
    if (isXl || !isWide || !railOpen) return
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key !== "Escape" || event.defaultPrevented) return
      if (isEditableKeyboardTarget(event.target)) return
      event.preventDefault()
      toggleRail()
    }
    window.addEventListener("keydown", onKeyDown)
    return () => window.removeEventListener("keydown", onKeyDown)
  }, [isXl, isWide, railOpen])

  const content = selectedTarget ? (
    <SelectedMatterBody
      target={selectedTarget}
      onSelectTab={onSelectTab}
      onClearTarget={onClearTarget}
    />
  ) : (
    <TodayRightView
      open={railOpen && isWide}
      onSelectRow={onSelectRow}
      doneRows={doneTodayRows}
    />
  )

  const panelLabel = t("pages:chatRight.panelTitle")

  return (
    <>
      {isXl && (
        <SidePanel
          open={railOpen}
          widthClass={RIGHT_RAIL_WIDTH_CLASS}
          test={{ "data-rail": "aside", "aria-label": panelLabel }}
        >
          {content}
        </SidePanel>
      )}
      {!isXl && isWide && railOpen && (
        <aside
          aria-label={panelLabel}
          data-rail="aside"
          data-rail-overlay="true"
          className="side-panel-body absolute inset-y-0 right-0 z-20 flex w-[min(420px,calc(100%-24px))] flex-col overflow-hidden border-l border-sidebar-border bg-sidebar shadow-[var(--sh-lg)]"
        >
          {content}
        </aside>
      )}
      <ChatRailSheet />
    </>
  )
}
