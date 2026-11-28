import { useEffect, useMemo, useRef, useState } from "react"
import { cn } from "cn"
import { ArchiveIcon, ArrowUpRightIcon, ChevronLeftIcon, ChevronRightIcon, RotateCcwIcon } from "lucide-react"
import type { HeroCue } from "@/bus"
import { DispatchDetails } from "@/bot-dispatch"
import { DependencyWaitPanel } from "@/dependency-wait-panel"
import {
  AlertDialog,
  AlertDialogAction,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
} from "@/components/ui/alert-dialog"
import { Button } from "@/components/ui/button"
import { Spinner } from "@/components/ui/spinner"
import { Textarea } from "@/components/ui/textarea"
import { decisionView, useOpenDecisions } from "@/data/sync"
import { useT } from "@/i18n"
import { isClosedItemState, itemStateSublabel, type ItemState } from "@/item-state"
import { Robot } from "@/robot"
import { archive, botName, closeRel, decideCards, getSession, type Item } from "@/store"
import { DecisionCard } from "@/thread/decision-card"
import { clip } from "@/thread/topics"
import { RunBar } from "@/thread/transcript"
import { RelNote, StatusDot } from "@/ui"
import { MUSE_POKE_DISMISS_MS } from "./constants"

export type ItemConfirmAction =
  | { kind: "pause" }
  | { kind: "resume" }
  | { kind: "drop" }
  | { kind: "done" }
  | { kind: "new_cycle"; goal?: string }

function stateToHeroCue(kind: ItemState["kind"]): HeroCue {
  switch (kind) {
    case "working":
    case "dispatching":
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
 * Confirmation dialog guarding every state-changing action on an item
 * (pause, resume, drop, mark done, start new cycle) to prevent accidental taps
 * on mobile and explain exact consequences before executing.
 */
export function ItemActionConfirmDialog({
  itemId,
  action,
  onClose,
  onConfirm,
}: {
  itemId: string
  action: ItemConfirmAction | null
  onClose: () => void
  onConfirm: (action: ItemConfirmAction) => Promise<void> | void
}) {
  const t = useT()
  const [busy, setBusy] = useState(false)

  useEffect(() => {
    if (!action) setBusy(false)
  }, [action])

  const copy = useMemo(() => {
    if (!action) return null
    switch (action.kind) {
      case "pause":
        return {
          title: t("views:item.confirm.pauseTitle", { id: itemId }),
          desc: t("views:item.confirm.pauseDesc"),
          ok: t("views:item.confirm.pauseOk"),
          destructive: false,
        }
      case "resume":
        return {
          title: t("views:item.confirm.resumeTitle", { id: itemId }),
          desc: t("views:item.confirm.resumeDesc"),
          ok: t("views:item.confirm.resumeOk"),
          destructive: false,
        }
      case "drop":
        return {
          title: t("views:item.dropTitle", { id: itemId }),
          desc: t("views:item.dropDesc"),
          ok: t("views:item.confirm.dropOk"),
          destructive: true,
        }
      case "done":
        return {
          title: t("views:item.confirm.doneTitle", { id: itemId }),
          desc: t("views:item.confirm.doneDesc"),
          ok: t("views:item.confirm.doneOk"),
          destructive: false,
        }
      case "new_cycle": {
        const trimmed = action.goal?.trim()
        return {
          title: t("views:item.confirm.newCycleTitle", { id: itemId }),
          desc: trimmed
            ? t("views:item.confirm.newCycleWithGoalDesc", { goal: clip(trimmed, 120) })
            : t("views:item.confirm.newCycleDesc"),
          ok: t("views:item.confirm.newCycleOk"),
          destructive: false,
        }
      }
    }
  }, [action, itemId, t])

  const submit = async () => {
    if (!action || busy) return
    setBusy(true)
    try {
      await onConfirm(action)
      onClose()
    } finally {
      setBusy(false)
    }
  }

  return (
    <AlertDialog open={!!action} onOpenChange={(o) => { if (!o && !busy) onClose() }}>
      <AlertDialogContent
        size="sm"
        data-confirm-dialog={action?.kind}
        data-drop-popover={action?.kind === "drop" ? "" : undefined}
      >
        <AlertDialogHeader>
          <AlertDialogTitle>{copy?.title}</AlertDialogTitle>
          <AlertDialogDescription>{copy?.desc}</AlertDialogDescription>
        </AlertDialogHeader>
        <AlertDialogFooter>
          <AlertDialogCancel disabled={busy} data-confirm-cancel>
            {t("common:action.cancel")}
          </AlertDialogCancel>
          <AlertDialogAction
            variant={copy?.destructive ? "destructive" : "default"}
            disabled={busy}
            onClick={() => void submit()}
            data-confirm-ok={action?.kind}
            data-drop-confirm={action?.kind === "drop" ? "" : undefined}
          >
            {busy && <Spinner className="size-3.5" />}
            {copy?.ok}
          </AlertDialogAction>
        </AlertDialogFooter>
      </AlertDialogContent>
    </AlertDialog>
  )
}

/**
 * Muse floating live stage for ItemView.
 * - Perched live Bot mascot runs on Steve's single shared MascotScheduler clock
 *   (pauses automatically when hidden / offscreen / prefers-reduced-motion).
 * - Preserves Visual System v2 quiet precision (no heavy card-in-card nesting)
 *   and all item-state DOM contracts (`[data-now][data-state]`, `p-4`/`p-5`).
 */
export function MuseItemStage({
  item,
  state,
  selectedSessionId,
  onSelectSession,
  onEnterSession,
  hoverDone,
  phone,
}: {
  item: Item
  state: ItemState
  selectedSessionId: string | null
  onSelectSession: (sid: string) => void
  onEnterSession: (sid: string) => void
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
  const compact = !item.waits.length && isClosedItemState(state)
  const sublabel = itemStateSublabel(state)
  const selectedSession = selectedSessionId ? getSession(selectedSessionId) : undefined
  const stageBotId = selectedSession?.b ?? item.b ?? "steve"
  const effectiveCue: HeroCue = pokeCue ?? (hoverDone ? "affirm" : stateToHeroCue(state.kind))

  const triggerPoke = () => {
    const msg =
      state.kind === "working" || state.kind === "dispatching"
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
  const mascotSize = phone ? 52 : 64

  return (
    <section
      className={cn(
        "anim-in relative",
        hasWaitCards
          ? "pt-2"
          : compact
            ? "steve-muse-stage rounded-xl bg-card p-4 shadow-[var(--lift)]"
            : "steve-muse-stage rounded-xl bg-card p-5 shadow-[var(--lift)]",
      )}
      data-now
      data-state={state.kind}
      data-muse-stage="item"
    >
      <div className={cn("flex items-start gap-3.5", compact && !hasWaitCards && "items-center")}>
        {/* Perched live Bot mascot (single shared MascotScheduler clock) */}
        <button
          type="button"
          onClick={triggerPoke}
          aria-label={t("views:item.muse.pokeTitle", { bot: botName(stageBotId) })}
          title={t("views:item.muse.pokeTitle", { bot: botName(stageBotId) })}
          data-muse-poke
          data-muse-mascot="item"
          className="steve-muse-perch shrink-0 cursor-pointer rounded-full outline-none transition-transform duration-180 hover:scale-[1.04] active:scale-95 focus-visible:ring-2 focus-visible:ring-ring"
        >
          <Robot k={stageBotId} size={mascotSize} live cue={effectiveCue} listenGlobalCue={false} />
        </button>

        <div className="min-w-0 flex-1">
          <div className="flex flex-wrap items-center gap-x-2 gap-y-1">
            <h2
              className={cn("type-headline text-foreground", state.kind === "working" && "shimmer shimmer-once")}
              data-state-title
            >
              {t(`views:itemState.${state.kind}`)}
            </h2>
            {sublabel && (
              <span className="type-footnote text-muted-foreground" data-state-sublabel={sublabel}>
                {t(`views:itemState.${sublabel}`)}
              </span>
            )}
            {selectedSessionId && (
              <Button
                size="xs"
                variant="ghost"
                onClick={() => onEnterSession(selectedSessionId)}
                className="ml-auto h-6 gap-1 px-2 type-footnote text-blue hover:bg-blue/10 hover:text-blue"
                data-muse-enter-session={selectedSessionId}
              >
                <span>{t("views:item.muse.enterSession")}</span>
                <ArrowUpRightIcon className="size-3" />
              </Button>
            )}
          </div>

          {speechText && (
            <p
              className="mt-1 inline-block rounded-lg bg-blue/8 px-2.5 py-1 type-footnote text-foreground/90 anim-in"
              data-muse-speech
            >
              {speechText}
            </p>
          )}

          {state.detail && !(item.waits.length > 0 && state.detail === item.waits[0].q) && (
            <p className="mt-1 line-clamp-3 break-words type-callout text-muted-foreground">
              {clip(state.detail, 360)}
            </p>
          )}
          {state.kind === "idle" && (
            <p className="mt-1 type-callout text-muted-foreground">{t("views:itemState.idleHint")}</p>
          )}

          {/* Sibling session switcher pills (multi-session relay) */}
          {item.ss.length > 1 && (
            <div className="mt-2.5 flex flex-wrap items-center gap-1" data-muse-sessions>
              {item.ss.map((sid) => {
                const s = getSession(sid)
                if (!s) return null
                const on = sid === selectedSessionId
                return (
                  <button
                    key={sid}
                    type="button"
                    onClick={() => onSelectSession(sid)}
                    data-muse-session-pill={sid}
                    className={cn(
                      "inline-flex h-6 cursor-pointer items-center gap-1.5 rounded-full px-2 type-footnote transition-colors",
                      on
                        ? "bg-blue/12 font-medium text-blue"
                        : "bg-muted/70 text-muted-foreground hover:bg-accent hover:text-foreground",
                    )}
                  >
                    <StatusDot s={s.st} />
                    <span className="font-mono">#{s.n}</span>
                    <span className="max-w-24 truncate">{botName(s.b ?? "steve")}</span>
                  </button>
                )
              })}
            </div>
          )}
        </div>
      </div>

      {/* Quiet borderless live progress strip for open sessions (zero nested card) */}
      {!compact && !hasWaitCards && selectedSessionId && (
        <div className="mt-3 border-t border-border/50 pt-2.5 empty:hidden" data-muse-live-bar>
          <RunBar k={selectedSessionId} />
        </div>
      )}

      {(item.dispatch || item.placement) && (
        <DispatchDetails dispatch={item.dispatch} placement={item.placement} unassigned={!item.b} />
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
      <div className="type-footnote font-medium text-foreground/80">{t("views:item.closedComposer.label")}</div>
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
          className="h-10 shrink-0 gap-1.5 rounded-xl px-4"
          onClick={() => onRequestNewCycle(goal.trim() || undefined)}
          data-closed-cycle-submit
        >
          <RotateCcwIcon className="size-3.5" />
          <span>{t("views:item.closedComposer.action")}</span>
        </Button>
      </div>
      <div className="type-footnote text-tertiary">{t("views:item.closedComposer.hint")}</div>
    </div>
  )
}
