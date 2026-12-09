import { itemView, itemViews, onViewKind, table, useOpenDecisions, useSettledDecisions, useSettledVersion } from "@/data/sync"
import { Fragment, memo, useCallback, useEffect, useRef, useState, useSyncExternalStore, type ReactNode, type RefObject } from "react"
import { BookOpenIcon, ChevronRightIcon } from "lucide-react"
import { VirtualList } from "@/components/virtual-list"
import { ItemSeparator } from "@/components/ui/item"
import { cn } from "cn"
import { Button } from "@/components/ui/button"
import { lang, useT } from "@/i18n"
import { nearTime } from "@/i18n/format"
import { InboxDone } from "@/inbox-done"
import { FOCUS_HIGHLIGHT_DURATION_MS, FOCUSED_CARD_RING_CLS } from "@/inbox-link"
import { reducedMotion } from "@/lib/motion"
import { dismissDrafts, done, memCards, pendingCards, snoozed, unsnooze, useShellStore, WT, type Orphan } from "@/store"
import { busyOf } from "@/thread/decide"
import { Chips, Empty, go, Group, ItemNo, Page, Row, SectionLabel, Segmented } from "@/ui"
import { DecisionCard } from "@/thread/decision-card"
import { Count } from "@/view-shared"

/** Matches the inbox page-length cutoff before TanStack windowing engages: keeps small owner queues mounted flat while bounding DOM nodes and `/context` fetches on large backlogs. */
const INBOX_VIRTUALIZE_THRESHOLD = 24

/* ibType is a decision type key ("all" or one of `types`); the chips show labels, mapped back on change */
let ibTab: "pending" | "done" = "pending"; let ibType = "all"
const onItemViews = (cb: () => void) => onViewKind("item", cb)
/** Track only items linked to open decisions or snoozed, so patches on unrelated items never re-render the inbox. */
function useInboxItemsVersion(decisions: ReturnType<typeof useOpenDecisions>) {
  const ids = decisions.map((d) => d.item_id).filter((id): id is string => !!id)
  const key = ids.join(",")
  const read = useCallback(() => {
    const t = table(), now = Date.now()
    let sig = ""
    for (const id of ids) {
      const v = itemView(id)
      sig += `${id}:${v ? t.entityVersion("item", id) : 0}|`
    }
    for (const v of itemViews()) {
      if (v.snooze && v.snooze.until > now) sig += `s:${v.id}:${v.snooze.until}|`
    }
    return sig
  }, [key]) // eslint-disable-line react-hooks/exhaustive-deps
  useSyncExternalStore(onItemViews, read)
}
export function InboxView({ focusDecisionId = null }: { focusDecisionId?: string | null }) {
  useShellStore()
  const t = useT()
  const decisions = useOpenDecisions()
  useInboxItemsVersion(decisions)
  const settledVer = useSettledVersion()
  const scroll = useRef<HTMLDivElement>(null)
  const [ignoring, setIgnoring] = useState(false)
  const [highlightedId, setHighlightedId] = useState<string | null>(focusDecisionId)
  const appliedFocusRef = useRef<string | null>(null)
  const fadeTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null)
  const [, f] = useState(0); const r = () => f((x) => x + 1)
  const all = pendingCards(decisions), sz = snoozed(), mems = memCards(decisions).length
  const p = all.filter((c) => c.w.tier === "decide")
  const drafts = new Map<string, Orphan[]>()
  const folded = all.filter((c) => c.w.tier === "folded")
  const focusInPendingDecide = !!focusDecisionId && p.some((c) => c.w.decision === focusDecisionId)
  const focusInFolded = !!focusDecisionId && folded.some((c) => c.w.decision === focusDecisionId)
  const focusInDrafts = !!focusDecisionId && all.some((c) => c.w.tier === "draft" && c.w.decision === focusDecisionId)
  const focusInPending = focusInPendingDecide || focusInFolded || focusInDrafts
  useSettledDecisions(ibTab === "done" || Boolean(focusDecisionId && appliedFocusRef.current !== focusDecisionId && !focusInPending))

  const clearFadeTimer = useCallback(() => {
    if (fadeTimerRef.current !== null) {
      clearTimeout(fadeTimerRef.current)
      fadeTimerRef.current = null
    }
  }, [])

  useEffect(() => () => clearFadeTimer(), [clearFadeTimer])

  useEffect(() => {
    clearFadeTimer()
    setHighlightedId(focusDecisionId)
    if (!focusDecisionId) appliedFocusRef.current = null
  }, [focusDecisionId, clearFadeTimer])

  const handleFocusLanded = useCallback((id: string) => {
    clearFadeTimer()
    fadeTimerRef.current = setTimeout(() => {
      setHighlightedId((cur) => (cur === id ? null : cur))
    }, FOCUS_HIGHLIGHT_DURATION_MS)
  }, [clearFadeTimer])

  useEffect(() => {
    if (!focusDecisionId || appliedFocusRef.current === focusDecisionId) return
    if (focusInPending) {
      appliedFocusRef.current = focusDecisionId
      if (ibTab !== "pending" || (focusInPendingDecide && ibType !== "all")) {
        ibTab = "pending"
        if (focusInPendingDecide) ibType = "all"
        r()
      }
      return
    }
    if (done().some((d) => d.decision === focusDecisionId)) {
      appliedFocusRef.current = focusDecisionId
      if (ibTab !== "done") {
        ibTab = "done"
        r()
      }
    }
  }, [focusDecisionId, focusInPending, focusInPendingDecide, settledVer])

  for (const c of all) {
    if (c.w.tier !== "draft") continue
    const key = c.w.space ?? c.w.decision
    const group = drafts.get(key)
    if (group) group.push(c)
    else drafts.set(key, [c])
  }
  async function ignoreDrafts() {
    setIgnoring(true)
    try { await dismissDrafts([...drafts.values()].flatMap((group) => group.map(({ w }) => w.decision))) }
    finally { setIgnoring(false) }
  }
  const baseVirtualize = all.length + sz.length > INBOX_VIRTUALIZE_THRESHOLD
  const types = ["accept", "approve", "ask", "propose", "fail", "confirm"] as const
  const typeKeys = ["all", ...types.filter((ty) => p.some((c) => c.w.type === ty))]
  const typeLabel = (k: string) => (k === "all" ? t("views:inbox.all") : WT[k])
  const currentType = typeKeys.includes(ibType) ? ibType : "all"
  const xs = p.filter((c) => currentType === "all" || c.w.type === currentType)
  return (
    <Page title={t("views:inbox.title")} sub={p.length ? t("views:inbox.sub", { count: p.length }) : t("views:inbox.subNone")} max={640} scrollRef={scroll}
      toolbar={<><Segmented value={ibTab} onChange={(v) => { ibTab = v; clearFadeTimer(); setHighlightedId(null); r() }} options={[["pending", t("views:inbox.tabPending")], ["done", t("views:inbox.tabDone")]] as const} /></>}>
      {ibTab === "pending" && <>
        {p.length > 0 && <Chips className="mb-6" value={typeLabel(currentType)} onChange={(v) => { ibType = typeKeys.find((k) => typeLabel(k) === v) ?? "all"; clearFadeTimer(); setHighlightedId(null); r() }} options={typeKeys.map(typeLabel)} />}
        {!all.length && !mems && !sz.length && <Empty title={t("views:inbox.emptyTitle")} sub={t("views:inbox.emptySub")} />}
        {mems > 0 && <button type="button" onClick={() => go("#/knowledge?tab=pending")} className="mb-8 flex w-full items-center gap-3 rounded-xl bg-card px-4 py-3 text-left type-body shadow-[var(--lift)] hover:shadow-[var(--lift-hover)]" data-inbox-mems>
          <span className="flex size-8 shrink-0 items-center justify-center rounded-lg bg-blue/10 text-blue"><BookOpenIcon className="size-4" strokeWidth={1.75} /></span><span className="min-w-0 flex-1">{t("views:inbox.mems", { count: mems })}</span><ChevronRightIcon className="size-4 shrink-0 text-tertiary" /></button>}
        <div className="flex flex-col gap-8">
          {types.map((ty) => {
            const g = xs.filter((c) => c.w.type === ty)
            const sectionHasFocus = !!focusDecisionId && g.some((c) => c.w.decision === focusDecisionId)
            return g.length ? <section key={ty} className="anim-in"><SectionLabel>{WT[ty]}<Count n={g.length} /></SectionLabel><InboxRows scroll={scroll} virtualize={baseVirtualize && !sectionHasFocus} rows={g.map((card) => ({ id: card.w.decision, card }))}
              render={({ card }) => <InboxDecision {...card} busy={busyOf(card.w)} shouldScroll={focusDecisionId === card.w.decision} focused={highlightedId === card.w.decision} onFocusLanded={handleFocusLanded} />} /></section> : null
          })}
          {drafts.size > 0 && <section data-inbox-drafts>
            <SectionLabel right={<Button size="xs" variant="ghost" disabled={ignoring} onClick={() => void ignoreDrafts()}>{t("views:inbox.ignoreDrafts")}</Button>}>
              {t("views:inbox.drafts")}<Count n={drafts.size} />
            </SectionLabel>
            <InboxRows scroll={scroll} virtualize={baseVirtualize && !focusInDrafts} estimate={65} rows={[...drafts].map(([id, group]) => ({ id, group }))}
              render={({ id, group }) => (
                <DraftGroupRow
                  id={id}
                  group={group}
                  focusDecisionId={focusDecisionId}
                  highlightedId={highlightedId}
                  onFocusLanded={handleFocusLanded}
                />
              )} />
          </section>}
          {folded.length > 0 && <section data-inbox-folded>
            <SectionLabel>{t("views:inbox.folded")}<Count n={folded.length} /></SectionLabel>
            <Group><InboxRows scroll={scroll} virtualize={baseVirtualize && !focusInFolded} gap={0} estimate={64} rows={folded.map((card) => ({ id: card.w.decision, card }))}
              render={({ card }) => <FoldedRow c={card} shouldScroll={focusDecisionId === card.w.decision} focused={highlightedId === card.w.decision} onFocusLanded={handleFocusLanded} />} /></Group>
          </section>}
          {sz.length > 0 && <section data-snoozed><SectionLabel>{t("views:inbox.snoozed")}<Count n={sz.length} /></SectionLabel>
            <InboxItemRows scroll={scroll} virtualize={baseVirtualize} rows={sz} render={(i) => <Row title={<span className="flex min-w-0 items-baseline gap-2"><ItemNo id={i.id} /><span className="min-w-0">{i.t}</span></span>} sub={t("views:inbox.snoozedAt", { type: WT[i.wait!.type], when: lang() === "zh-CN" ? i.snooze : nearTime(i.snoozeUntil) })}><Button size="xs" variant="ghost" className="text-muted-foreground" onClick={() => unsnooze(i.id)} data-unsnooze>{t("views:inbox.handleNow")}</Button></Row>} /></section>}
        </div>
      </>}
      {ibTab === "done" && <InboxDone focusDecisionId={focusDecisionId} highlightedId={highlightedId} onFocusLanded={handleFocusLanded} />}
    </Page>
  )
}

type InboxListProps<T> = {
  scroll: RefObject<HTMLDivElement | null>
  rows: T[]
  render: (row: T) => ReactNode
  virtualize: boolean
}

/* The total page length determines whether to window every group. */
function InboxRows<T extends { id: string }>({ scroll, rows, render, virtualize, estimate = 200, gap = 12 }: InboxListProps<T> & { estimate?: number; gap?: number }) {
  if (virtualize) return <VirtualList scroll={scroll} rows={rows} render={render} estimate={estimate} gap={gap} />
  return <div className="flex flex-col" style={{ gap }}>{rows.map((row) => <Fragment key={row.id}>{render(row)}</Fragment>)}</div>
}

function InboxItemRows<T extends { id: string }>({ scroll, rows, render, virtualize }: InboxListProps<T>) {
  if (!virtualize) return <Group>{rows.map((row) => <Fragment key={row.id}>{render(row)}</Fragment>)}</Group>
  return <Group><VirtualList scroll={scroll} rows={rows.map((row, index) => ({ id: row.id, row, index }))} estimate={58}
    render={({ row, index }) => <>{index > 0 && <ItemSeparator className="mx-2 my-0 w-auto!" />}{render(row)}</>} /></Group>
}

function useScrollFocusedIntoView<T extends HTMLElement>(
  decisionId: string | null,
  active: boolean,
  onFocusLanded?: (id: string) => void,
) {
  const ref = useRef<T>(null)
  const scrolledIdRef = useRef<string | null>(null)
  useEffect(() => {
    if (!active || !decisionId || scrolledIdRef.current === decisionId || !ref.current) return
    scrolledIdRef.current = decisionId
    ref.current.scrollIntoView({ behavior: reducedMotion() ? "auto" : "smooth", block: "center" })
    onFocusLanded?.(decisionId)
  }, [active, decisionId, onFocusLanded])
  return ref
}

const InboxDecision = memo(function InboxDecision({
  i,
  w,
  shouldScroll,
  focused,
  onFocusLanded,
}: Orphan & { busy: boolean; shouldScroll: boolean; focused: boolean; onFocusLanded: (id: string) => void }) {
  const ref = useScrollFocusedIntoView<HTMLDivElement>(w.decision, shouldScroll, onFocusLanded)
  return (
    <div
      ref={ref}
      data-inbox-decision={w.decision}
      data-decision-focused={focused ? "true" : undefined}
      className={cn("scroll-mt-6 rounded-[calc(var(--radius)+4px)] transition-shadow duration-300", focused && FOCUSED_CARD_RING_CLS)}
    >
      <DecisionCard key={w.decision} i={i} w={w} />
    </div>
  )
})

function DraftGroupRow({
  id,
  group,
  focusDecisionId,
  highlightedId,
  onFocusLanded,
}: {
  id: string
  group: Orphan[]
  focusDecisionId: string | null
  highlightedId: string | null
  onFocusLanded: (id: string) => void
}) {
  const t = useT()
  const c = group[group.length - 1]
  const scrollDraft = focusDecisionId !== null ? group.find((g) => g.w.decision === focusDecisionId) : undefined
  const focusedDraft = highlightedId !== null ? group.find((g) => g.w.decision === highlightedId) : undefined
  const ref = useScrollFocusedIntoView<HTMLDivElement>(scrollDraft?.w.decision ?? null, Boolean(scrollDraft), onFocusLanded)
  return (
    <div
      ref={ref}
      className={cn("flex flex-col gap-1 scroll-mt-6 rounded-xl transition-shadow duration-300", focusedDraft && FOCUSED_CARD_RING_CLS)}
      data-draft-conversation={id}
      data-inbox-decision={focusedDraft?.w.decision ?? scrollDraft?.w.decision}
      data-decision-focused={focusedDraft ? "true" : undefined}
    >
      <Button variant="ghost" className="h-auto min-w-0 justify-between px-2 py-2 text-left" onClick={() => go("#/c/" + encodeURIComponent("chan:" + id))}>
        <span className="min-w-0"><span className="block truncate">{c.w.q}</span><span className="block truncate text-muted-foreground">{c.w.draft}</span></span>
        <ChevronRightIcon aria-hidden />
      </Button>
      {group.length > 1 && <span className="px-1 type-footnote text-tertiary">{t("views:inbox.olderDrafts", { count: group.length - 1 })}</span>}
    </div>
  )
}

/** a folded card: one line with why; it opens in place */
function FoldedRow({
  c,
  shouldScroll = false,
  focused = false,
  onFocusLanded,
}: {
  c: ReturnType<typeof pendingCards>[number]
  shouldScroll?: boolean
  focused?: boolean
  onFocusLanded?: (id: string) => void
}) {
  const t = useT()
  const [open, setOpen] = useState(shouldScroll || focused)
  useEffect(() => {
    if (shouldScroll || focused) setOpen(true)
  }, [shouldScroll, focused])
  const ref = useScrollFocusedIntoView<HTMLDivElement>(c.w.decision, open && shouldScroll, onFocusLanded)
  return <div data-folded={c.w.folded}>
    <Row onClick={() => setOpen(!open)} title={<span className="min-w-0 truncate">{c.w.q}</span>}
      sub={<span className="text-tertiary">{c.w.folded && t(`views:inbox.foldedWhy.${c.w.folded}`)}</span>}><ChevronRightIcon className={cn("size-4 text-tertiary transition-transform", open && "rotate-90")} /></Row>
    {open && (
      <div
        ref={ref}
        data-inbox-decision={c.w.decision}
        data-decision-focused={focused ? "true" : undefined}
        className={cn("mx-2 mb-3 scroll-mt-6 rounded-[calc(var(--radius)+4px)] transition-shadow duration-300", focused && FOCUSED_CARD_RING_CLS)}
      >
        <DecisionCard key={c.w.decision} i={c.i} w={c.w} />
      </div>
    )}
  </div>
}
