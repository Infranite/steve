import { useEffect, useMemo, useRef, useState } from "react"
import { cn } from "cn"
import { ArchiveIcon, ChevronLeftIcon, ChevronRightIcon, CircleAlertIcon, CircleSlashIcon } from "lucide-react"
import { ANALYSIS_REPORT_UNREADABLE_KEY, analysisReportDotStatus, analysisReportLabelKey, analysisReportTone, closedAnalysisReportDisplay } from "@/analysis-report"
import { AnalysisReportActions } from "@/github/analysis-report-actions"
import type { HeroCue } from "@/bus"
import { BlockedPlacement, PlacementWhy } from "@/bot-dispatch"
import { DependencyWaitPanel } from "@/dependency-wait-panel"
import { Button } from "@/components/ui/button"
import { Textarea } from "@/components/ui/textarea"
import { decisionsForSession, decisionView, useOpenDecisions } from "@/data/sync"
import { useT } from "@/i18n"
import { isClosedItemState, itemStateSublabel, type ItemState, type StateKind } from "@/item-state"
import { permissionCommand } from "@/permission-question"
import { Robot } from "@/robot"
import { archive, botName, closeRel, decideCards, getSession, type Item } from "@/store"
import { DecisionCard } from "@/thread/decision-card"
import { clip } from "@/thread/topics"
import { RunBar } from "@/thread/transcript"
import { RelNote, StatusDot } from "@/ui"
import { MUSE_MASCOT_PHONE_PX, MUSE_MASCOT_PX, MUSE_POKE_DISMISS_MS } from "./constants"

/* the state word's ink: only what waits on the owner, and a failure, take a colour; the rest reads as text */
const STATE_INK: Record<ItemState["tone"], string> = {
  run: "text-foreground", wait: "text-attention", pause: "text-muted-foreground",
  done: "text-foreground", fail: "text-destructive", neutral: "text-muted-foreground",
}

const oneLine = (s: unknown) => String(s ?? "").replace(/\s+/g, " ").trim()

function stageDotStatus(kind: StateKind): string {
  switch (kind) {
    case "working":
    case "dispatching":
    case "waitingSubtasks":
    case "closing":
      return "run"
    case "asking":
    case "proposed":
      return "wait"
    case "failed":
      return "fail"
    case "done":
      return "done"
    case "paused":
      return "pause"
    case "blocked":
      return "block"
    case "queued":
      return "prop"
    case "idle":
    case "dropped":
      return "idle"
  }
}

function stateToHeroCue(kind: ItemState["kind"]): HeroCue {
  switch (kind) {
    case "working":
    case "dispatching":
    case "waitingSubtasks":
    case "closing":
      return "think"
    case "asking":
    case "proposed":
      return "inspect"
    case "blocked":
    case "queued":
      return "wary"
    case "done":
      return "success"
    case "failed":
      return "failure"
    case "paused":
    case "dropped":
    case "idle":
      return "idle"
  }
}

/**
 * The item's status line: the live Bot mascot (on Steve's single shared MascotScheduler clock, paused when hidden,
 * offscreen or under reduced motion), the state in a word and the latest progress, then only what needs the owner.
 * DOM contract: `[data-now][data-state]`; it is a line, never a card (no fill, shadow or gradient).
 */
export function MuseItemStage({
  item,
  state,
  selectedSessionId,
  onSelectSession,
  onEnterSession,
  workflowProgress,
  hoverDone,
  phone,
}: {
  item: Item
  state: ItemState
  selectedSessionId: string | null
  onSelectSession: (sid: string) => void
  onEnterSession: (sid: string) => void
  workflowProgress?: string
  hoverDone: boolean
  phone: boolean
}) {
  const t = useT()
  const openDecs = useOpenDecisions()
  const [deckIndex, setDeckIndex] = useState(0)
  const [pokeSpeech, setPokeSpeech] = useState<string | null>(null)
  const [pokeCue, setPokeCue] = useState<HeroCue | null>(null)
  const pokeTimer = useRef<number | null>(null)

  useEffect(() => {
    setDeckIndex(0)
    setPokeSpeech(null)
    setPokeCue(null)
  }, [item.id])

  useEffect(() => () => {
    if (pokeTimer.current != null) window.clearTimeout(pokeTimer.current)
  }, [])

  const pendingCards = useMemo(() => {
    const seen = new Set<string>()
    const list: { key: string; i: Item; w: Item["waits"][number] }[] = []
    for (const w of item.waits) {
      if (seen.has(w.decision)) continue
      seen.add(w.decision)
      list.push({ key: w.decision, i: item, w })
    }
    if (!item.b) {
      for (const c of decideCards(openDecs)) {
        if (seen.has(c.w.decision) || c.w.subject !== "no_executor") continue
        const dv = decisionView(c.w.decision)
        if (!(dv?.question.kind === "key" && dv.question.template.code === "no_executor" && dv.question.template.items.some((it) => it.id === item.id))) continue
        seen.add(c.w.decision)
        list.push({ key: c.w.decision, i: c.i, w: c.w })
      }
    }
    return list
  }, [item, openDecs])

  const safeDeckIdx = pendingCards.length ? Math.min(deckIndex, pendingCards.length - 1) : 0
  const hasWaitCards = pendingCards.length > 0
  const sublabel = itemStateSublabel(state)
  const selectedSession = selectedSessionId ? getSession(selectedSessionId) : undefined
  const stageBotId = selectedSession?.b ?? item.b ?? "steve"
  const effectiveCue: HeroCue = pokeCue ?? (hoverDone ? "affirm" : stateToHeroCue(state.kind))

  const triggerPoke = () => {
    const msg =
      state.kind === "working" || state.kind === "dispatching" || state.kind === "waitingSubtasks"
        ? t("views:item.muse.pokeRunning")
        : state.kind === "asking" || state.kind === "proposed"
          ? t("views:item.muse.pokeWaiting")
          : state.kind === "done"
            ? t(phone ? "views:item.muse.pokeDoneMobile" : "views:item.muse.pokeDone")
            : state.kind === "blocked"
              ? t("views:item.muse.pokeBlocked")
              : t("views:item.muse.pokeDefault")
    setPokeSpeech(msg)
    setPokeCue(state.kind === "done" ? "love" : "affirm")
    if (pokeTimer.current != null) window.clearTimeout(pokeTimer.current)
    pokeTimer.current = window.setTimeout(() => {
      setPokeSpeech(null)
      setPokeCue(null)
      pokeTimer.current = null
    }, MUSE_POKE_DISMISS_MS)
  }

  const speechText = pokeSpeech ?? (hoverDone ? t(phone ? "views:item.muse.hoverDoneSpeechMobile" : "views:item.muse.hoverDoneSpeech") : null)
  const mascotSize = phone ? MUSE_MASCOT_PHONE_PX : MUSE_MASCOT_PX
  const detail = state.detail && !(item.waits.length > 0 && state.detail === item.waits[0].q) ? state.detail : null
  const reportDisplay = closedAnalysisReportDisplay(state.kind, item.isAnalysisReport, item.analysisReport)
  const closedReport = reportDisplay?.kind === "report" ? reportDisplay.report : undefined

  const liveSlot = (() => {
    if (state.kind === "waitingSubtasks") {
      return null
    }
    if (state.kind === "asking" || state.kind === "proposed") {
      const sessionOpenDecs = selectedSessionId ? decisionsForSession(selectedSessionId) : []
      if (selectedSessionId && (selectedSession?.st === "run" || selectedSession?.st === "wait") && sessionOpenDecs.length > 0) {
        return <RunBar k={selectedSessionId} className="mb-0" />
      }
      const permWait = item.waits.find((w) => w.type === "approve" && w.subject === "tool_call")
      if (permWait) {
        const permCmd = oneLine(permissionCommand(permWait.q))
        return (
          <div
            role="status"
            aria-live="polite"
            data-runbar="wait"
            data-runbar-wait-kind="permission"
            data-muse-status-strip={state.kind}
            className="flex min-h-10 items-center gap-2.5 rounded-xl border border-attention/25 bg-attention/[0.08] px-3.5 py-2 type-callout"
          >
            <span className="inline-flex shrink-0 items-center gap-1.5 font-medium text-attention" data-runbar-state>
              <StatusDot s="wait" />
              <span>{t("core:runBar.awaitingApproval")}</span>
            </span>
            {permCmd && (
              <>
                <span className="h-3.5 w-px shrink-0 bg-attention/30" aria-hidden />
                <span className="min-w-0 flex-1 truncate text-foreground" data-doing title={permCmd}>{permCmd}</span>
              </>
            )}
          </div>
        )
      }
      const waitText = hasWaitCards ? "" : oneLine(item.waits[0]?.q || t("views:itemState.proposed"))
      return (
        <div
          role="status"
          aria-live="polite"
          data-runbar="wait"
          data-muse-status-strip={state.kind}
          className="flex min-h-10 items-center gap-2.5 rounded-xl border border-attention/25 bg-attention/[0.08] px-3.5 py-2 type-callout"
        >
          <StatusDot s="wait" className="mx-0.5" />
          <span className="shrink-0 font-medium text-attention" data-runbar-state>{t("core:runBar.wait")}</span>
          {waitText && <span className="min-w-0 flex-1 truncate text-muted-foreground" data-doing title={waitText}>{waitText}</span>}
        </div>
      )
    }
    if (selectedSessionId && selectedSession?.st === "run") {
      return <RunBar k={selectedSessionId} className="mb-0" />
    }
    if (state.kind === "dispatching") {
      return (
        <div
          role="status"
          aria-live="polite"
          data-runbar="run"
          data-muse-status-strip="dispatching"
          className="flex min-h-10 items-center gap-2.5 rounded-xl border border-blue/20 bg-blue/[0.07] px-3.5 py-2 type-callout dark:border-blue/25 dark:bg-blue/[0.11]"
        >
          <span className="inline-flex shrink-0 items-center gap-1.5 font-medium text-blue" data-runbar-state>
            <StatusDot s="run" />
            <span>{t("core:runBar.executing")}</span>
          </span>
          <span className="h-3.5 w-px shrink-0 bg-blue/25" aria-hidden />
          <span className="min-w-0 flex-1 truncate text-foreground" data-doing>{t("views:itemState.dispatching")}</span>
        </div>
      )
    }
    if (selectedSessionId && selectedSession?.st === "wait") {
      return <RunBar k={selectedSessionId} className="mb-0" />
    }
    if (state.kind === "failed") {
      const failDetail = state.detail ? oneLine(state.detail) : ""
      return (
        <div
          role="status"
          aria-live="polite"
          data-runbar="fail"
          data-muse-status-strip="failed"
          className="flex min-h-10 items-center gap-2.5 rounded-xl border border-destructive/25 bg-destructive/[0.07] px-3.5 py-2 type-callout"
        >
          <CircleAlertIcon className="size-4 shrink-0 text-destructive" strokeWidth={1.75} />
          <span className="shrink-0 font-medium text-destructive" data-runbar-state>{t("core:runBar.fail")}</span>
          {failDetail && <span className="min-w-0 flex-1 truncate text-muted-foreground" data-doing title={failDetail}>{failDetail}</span>}
        </div>
      )
    }
    if (selectedSessionId && selectedSession && !isClosedItemState(state)) {
      const idleFallback = state.kind === "paused" || state.kind === "idle" || state.kind === "blocked"
        ? { label: t(`views:itemState.${state.kind}`), kind: state.kind }
        : undefined
      return <RunBar k={selectedSessionId} className="mb-0" idleFallback={idleFallback} />
    }
    if (state.kind === "paused" || state.kind === "idle" || state.kind === "blocked") {
      return (
        <div
          role="status"
          aria-live="polite"
          data-runbar="stop"
          data-muse-status-strip={state.kind}
          className="flex min-h-9 items-center gap-2.5 rounded-xl border border-border/80 bg-muted/45 px-3.5 py-1.5 type-callout"
        >
          <CircleSlashIcon className="size-4 shrink-0 text-muted-foreground" strokeWidth={1.75} />
          <span className="shrink-0 font-medium text-foreground/85" data-runbar-state>{t(`views:itemState.${state.kind}`)}</span>
        </div>
      )
    }
    return null
  })()

  /* The page's one answer to "what is happening": the live mascot, the state in a word, the latest progress, and the
   * current live step bar in a fixed position. Historical details stay folded below; what needs the owner follows. */
  return (
    <section className="anim-in relative" data-now data-state={state.kind} data-muse-stage="item">
      <div className="flex items-start gap-3">
        <button
          type="button"
          onClick={triggerPoke}
          aria-label={t("views:item.muse.pokeTitle", { bot: botName(stageBotId) })}
          title={t("views:item.muse.pokeTitle", { bot: botName(stageBotId) })}
          data-muse-poke
          data-muse-mascot="item"
          className="shrink-0 cursor-pointer rounded-full outline-none transition-transform duration-180 hover:scale-[1.04] active:scale-95 focus-visible:ring-2 focus-visible:ring-ring"
        >
          <Robot k={stageBotId} size={mascotSize} live cue={effectiveCue} listenGlobalCue={false} />
        </button>

        <div className={cn("min-w-0 flex-1", !detail && !speechText && state.kind !== "done" && "self-center")}>
          <div className="flex min-w-0 flex-wrap items-center gap-x-2 gap-y-0.5">
            {closedReport ? (
              <>
                <StatusDot s={analysisReportDotStatus(closedReport.state)} />
                <h2
                  className={cn("type-headline", STATE_INK[analysisReportTone(closedReport.state)])}
                  data-state-title
                  data-analysis-report-status={closedReport.state}
                >
                  {t(analysisReportLabelKey(closedReport))}
                </h2>
              </>
            ) : reportDisplay?.kind === "unreadable" ? (
              <>
                <StatusDot s="idle" />
                <h2
                  className={cn("type-headline", STATE_INK.neutral)}
                  data-state-title
                  data-analysis-report-status="unreadable"
                >
                  {t(ANALYSIS_REPORT_UNREADABLE_KEY)}
                </h2>
              </>
            ) : (
              <>
                <StatusDot s={stageDotStatus(state.kind)} />
                <h2 className={cn("type-headline", STATE_INK[state.tone])} data-state-title>
                  {t(`views:itemState.${state.kind}`)}
                </h2>
              </>
            )}
            {state.kind === "waitingSubtasks" && workflowProgress && (
              <span className="type-footnote tabular-nums text-muted-foreground" data-state-workflow-progress>
                · {workflowProgress}
              </span>
            )}
            {sublabel && (
              <span className="type-footnote text-muted-foreground" data-state-sublabel={sublabel}>
                {t(`views:itemState.${sublabel}`)}
              </span>
            )}
            {selectedSessionId && (
              <button
                type="button"
                onClick={() => onEnterSession(selectedSessionId)}
                className="ml-auto inline-flex shrink-0 cursor-pointer items-center gap-0.5 type-footnote text-muted-foreground hover:text-foreground"
                data-muse-enter-session={selectedSessionId}
              >
                <span>{t("views:item.muse.enterSession", { n: getSession(selectedSessionId)?.n ?? "" })}</span>
                <ChevronRightIcon className="size-3.5" />
              </button>
            )}
          </div>

          {speechText && (
            <p className="mt-0.5 type-callout text-foreground/85 anim-in" data-muse-speech>{speechText}</p>
          )}
          {!speechText && detail && (
            <p className="mt-0.5 line-clamp-2 break-words type-callout text-muted-foreground" data-now-detail>
              {clip(detail, 360)}
            </p>
          )}
          {!speechText && state.kind === "idle" && !detail && (
            <p className="mt-0.5 type-callout text-muted-foreground">{t("views:itemState.idleHint")}</p>
          )}

          {closedReport && (
            <AnalysisReportActions itemId={item.id} report={closedReport} />
          )}

          {item.placement?.reason === "coordinator_deferred" && (
            <div className="mt-1"><PlacementWhy value={item.placement} detail /></div>
          )}

          {/* several sessions relayed on this item: which one the line follows */}
          {item.ss.length > 1 && (
            <div className="mt-1.5 flex flex-wrap items-center gap-x-3 gap-y-1 type-footnote" data-muse-sessions>
              {item.ss.map((sid) => {
                const s = getSession(sid)
                if (!s) return null
                const on = sid === selectedSessionId
                return (
                  <button
                    key={sid}
                    type="button"
                    onClick={() => onSelectSession(sid)}
                    aria-pressed={on}
                    data-muse-session-pill={sid}
                    className={cn("inline-flex cursor-pointer items-center gap-1.5", on ? "font-medium text-foreground" : "text-muted-foreground hover:text-foreground")}
                  >
                    <StatusDot s={s.st} />
                    <span className="tabular-nums">#{s.n}</span>
                    {(s.b ?? "steve") !== item.b && <span className="max-w-24 truncate">{botName(s.b ?? "steve")}</span>}
                  </button>
                )
              })}
            </div>
          )}
        </div>
      </div>

      {/* Fixed live execution / state bar: keeps current command/tool or state change visible at a glance */}
      <div className="mt-3 empty:hidden" data-muse-live-bar>
        {liveSlot}
      </div>

      {/* a placement is said on this line only when it is out of the ordinary: none could be made (below), or Steve took
       *  the work itself because no Bot could (above, beside the state). Why an ordinary choice was made is under 执行 */}
      {!item.b && item.dispatch?.blocked && (
        <div className="mt-3"><BlockedPlacement blocked={item.dispatch.blocked} /></div>
      )}

      {/* Unified Pending Action Deck: single card renders directly; 2+ waits switch cleanly via 1 / N tabs */}
      {hasWaitCards && (
        <div className="mt-4 flex flex-col gap-2.5" data-pending-deck={pendingCards.length}>
          {pendingCards.length > 1 && (
            <div className="flex items-center justify-between gap-2 type-footnote text-attention">
              <span className="font-medium">
                {t("views:item.muse.pendingDeck")} ·{" "}
                {t("views:item.muse.pendingStep", { index: safeDeckIdx + 1, total: pendingCards.length })}
              </span>
              <div className="inline-flex items-center gap-1">
                <Button
                  size="icon-xs"
                  variant="ghost"
                  disabled={safeDeckIdx <= 0}
                  onClick={() => setDeckIndex((n) => Math.max(0, n - 1))}
                  data-deck-prev
                >
                  <ChevronLeftIcon className="size-3.5" />
                </Button>
                <Button
                  size="icon-xs"
                  variant="ghost"
                  disabled={safeDeckIdx >= pendingCards.length - 1}
                  onClick={() => setDeckIndex((n) => Math.min(pendingCards.length - 1, n + 1))}
                  data-deck-next
                >
                  <ChevronRightIcon className="size-3.5" />
                </Button>
              </div>
            </div>
          )}
          <DecisionCard
            key={pendingCards[safeDeckIdx].key}
            i={pendingCards[safeDeckIdx].i}
            w={pendingCards[safeDeckIdx].w}
            showItem={false}
          />
        </div>
      )}

      {item.rel && (
        <RelNote
          rel={item.rel}
          box={item.rel.tone !== "ok"}
          className="mt-3"
          onClose={item.rel.tone === "fail" ? () => closeRel(item) : undefined}
        />
      )}

      {item.dependencyWait && !!item.deps?.length && (
        <div className="mt-4">
          <DependencyWaitPanel key={`${item.id}:${item.dependencyWait.cycle}`} item={item.id} wait={item.dependencyWait} />
        </div>
      )}
    </section>
  )
}

/**
 * Explicit bottom bar for closed items:
 * - Unarchived `done` / `fail` items show an explicit "开新一轮" (Start new cycle)
 *   input + button that opens the confirmation dialog and calls `POST /api/items/{id}/lifecycle`.
 * - Dropped and archived items do NOT offer "开新一轮" in the composer.
 */
export function ClosedItemCycleComposer({
  item,
  goal,
  onGoalChange,
  onRequestNewCycle,
}: {
  item: Item
  goal: string
  onGoalChange: (value: string) => void
  onRequestNewCycle: (goal?: string) => void
}) {
  const t = useT()

  if (item.arch) {
    return (
      <div
        className="flex flex-wrap items-center gap-3 rounded-xl bg-muted/60 px-4 py-3 type-callout text-muted-foreground"
        data-closed-notice="archived"
      >
        <ArchiveIcon className="size-4 shrink-0" />
        <span className="min-w-0 flex-1">{t("views:item.closedComposer.archivedHint")}</span>
        <Button size="sm" variant="outline" onClick={() => archive([item.id], false)}>
          {t("views:item.restore")}
        </Button>
      </div>
    )
  }

  if (item.st === "drop") {
    return (
      <div
        className="rounded-xl bg-muted/60 px-4 py-3 type-callout text-muted-foreground"
        data-closed-notice="dropped"
      >
        {t("views:item.closedComposer.droppedHint")}
      </div>
    )
  }

  return (
    <div className="flex flex-col gap-2" data-closed-cycle-composer>
      <div className="flex flex-col gap-2 sm:flex-row sm:items-end">
        <Textarea
          rows={2}
          value={goal}
          onChange={(e) => onGoalChange(e.target.value)}
          onKeyDown={(e) => {
            if ((e.metaKey || e.ctrlKey) && e.key === "Enter") {
              e.preventDefault()
              onRequestNewCycle(goal.trim() || undefined)
            }
          }}
          placeholder={t("views:item.closedComposer.placeholder")}
          className="min-h-11 flex-1 resize-none rounded-xl"
          data-closed-cycle-input
        />
        <Button
          size="sm"
          variant="outline"
          className="h-10 shrink-0 rounded-xl px-4"
          onClick={() => onRequestNewCycle(goal.trim() || undefined)}
          data-closed-cycle-submit
        >
          {t("views:item.closedComposer.action")}
        </Button>
      </div>
    </div>
  )
}
