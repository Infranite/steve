import { useEffect, useMemo, useRef, useState } from "react"
import { cn } from "cn"
import { ArchiveIcon, ChevronLeftIcon, ChevronRightIcon } from "lucide-react"
import type { HeroCue } from "@/bus"
import { BlockedPlacement, PlacementWhy } from "@/bot-dispatch"
import { DependencyWaitPanel } from "@/dependency-wait-panel"
import { Button } from "@/components/ui/button"
import { Textarea } from "@/components/ui/textarea"
import { decisionView, useOpenDecisions } from "@/data/sync"
import { useT } from "@/i18n"
import { itemStateSublabel, type ItemState } from "@/item-state"
import { Robot } from "@/robot"
import { archive, botName, closeRel, decideCards, getSession, type Item } from "@/store"
import { DecisionCard } from "@/thread/decision-card"
import { clip } from "@/thread/topics"
import { RelNote, StatusDot } from "@/ui"
import { MUSE_MASCOT_PHONE_PX, MUSE_MASCOT_PX, MUSE_POKE_DISMISS_MS } from "./constants"

/* the state word's ink: only what waits on the owner, and a failure, take a colour; the rest reads as text */
const STATE_INK: Record<ItemState["tone"], string> = {
  run: "text-foreground", wait: "text-attention", pause: "text-muted-foreground",
  done: "text-foreground", fail: "text-destructive", neutral: "text-muted-foreground",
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

  /* The page's one answer to "what is happening": the live mascot, the state in a word, the latest thing the Bot said it
   * is doing, and the way into the session. No card, no command line, no dispatch reasoning (that is in the activity
   * below and on the session page); what needs the owner (a blocked placement, a decision, a release, a prerequisite)
   * follows and is the only emphasis. */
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

        <div className={cn("min-w-0 flex-1", !detail && !speechText && "self-center")}>
          <div className="flex min-w-0 items-baseline gap-2">
            <h2 className={cn("type-headline", STATE_INK[state.tone])} data-state-title>
              {t(`views:itemState.${state.kind}`)}
            </h2>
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
