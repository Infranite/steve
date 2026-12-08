import { getItem, st } from "@/store"
import { useEffect, useRef, useState } from "react"
import { hasMoreSettled, loadMoreSettled, useSettledVersion } from "@/data/sync"
import { ChevronRightIcon, RotateCcwIcon } from "lucide-react"
import { Button } from "@/components/ui/button"
import { useT } from "@/i18n"
import { dayHeading, hm } from "@/i18n/format"
import { cn } from "@/lib/utils"
import { done, toast, undoDecision, useShellStore, WT, type Done } from "@/store"
import { clip } from "@/thread/topics"
import { Chips, Empty, go, Group, ItemNo, permissionQuestion, RelNote, SectionLabel } from "@/ui"
import { disambiguateActors, formatActorName, resolveActor, type Actor } from "@/actor"
import { ActorAvatar } from "@/components/actor-avatar"
import { FOCUSED_CARD_RING_CLS } from "@/inbox-link"
import { reducedMotion } from "@/lib/motion"

/* 已处理: the decisions of the last 7 days, read back to check what was decided and by whom. A day holds one row per
 * item, the latest outcome first, so an item that stalled ten times is one line, not ten; the row opens to every
 * decision with its question and, while it can still be taken back, an undo. Decisions that lapsed on their own
 * (the item started again, was dropped) are their own filter: they needed nothing from you. */

type Who = "you" | "others" | "steve" | "lapsed"
const whoOf = (d: Done): Who => {
  if (d.how === "expired") return "lapsed"
  if (d.resolvedBy === "steve") return "steve"
  if (d.resolvedBy && d.resolvedBy !== "me" && st.me?.user_id && d.resolvedBy !== st.me.user_id) return "others"
  return "you"
}
type Entry = { d: Done; who: Who; actor: Actor; extra?: string }

let filter: "all" | Who = "all"

function Outcome({ d, who, actor, extra, line }: { d: Done; who: Who; actor: Actor; extra?: string; line?: boolean }) {
  const t = useT()
  const shown = formatActorName(actor.name, extra, (n, ex) => t("common:actor.disambiguated", { name: n, extra: ex }))
  if (d.rel) return <span className="inline-flex min-w-0 items-center gap-1.5"><ActorAvatar actor={actor} disambiguator={extra} size={16} /><RelNote rel={d.rel} className="inline-flex" /></span>
  const text = who === "lapsed" ? t("views:inbox.expired", { choice: d.choice })
    : who === "steve" ? t("views:inbox.steveChose", { choice: d.choice })
    : who === "others" ? (d.how === "dismissed" ? t("views:inbox.dismissedBy", { who: shown }) : t("views:inbox.choseBy", { who: shown, choice: d.choice }))
    : d.how === "dismissed" ? t("views:inbox.dismissed") : t("views:inbox.chose", { choice: d.choice })
  return (
    <span className={cn("inline-flex min-w-0 items-center gap-1.5", who === "lapsed" && "text-tertiary")}>
      <ActorAvatar actor={actor} disambiguator={extra} size={16} />
      <span className={line ? "min-w-0 truncate" : "min-w-0 [overflow-wrap:anywhere] line-clamp-3"}>{text}{d.undone ? ` · ${t("views:inbox.undone")}` : ""}</span>
    </span>
  )
}

function ItemDay({
  id,
  xs,
  focusDecisionId,
  highlightedId,
  onFocusLanded,
}: {
  id: string
  xs: Entry[]
  focusDecisionId?: string | null
  highlightedId?: string | null
  onFocusLanded?: (id: string) => void
}) {
  const t = useT()
  const hasFocus = !!focusDecisionId && xs.some((x) => x.d.decision === focusDecisionId)
  const [open, setOpen] = useState(hasFocus)
  const focusedRef = useRef<HTMLDivElement>(null)
  const scrolledIdRef = useRef<string | null>(null)
  useEffect(() => {
    if (hasFocus) setOpen(true)
  }, [hasFocus])
  useEffect(() => {
    if (!open || !hasFocus || !focusDecisionId || scrolledIdRef.current === focusDecisionId || !focusedRef.current) return
    scrolledIdRef.current = focusDecisionId
    focusedRef.current.scrollIntoView({ behavior: reducedMotion() ? "auto" : "smooth", block: "center" })
    onFocusLanded?.(focusDecisionId)
  }, [open, hasFocus, focusDecisionId, onFocusLanded])
  const last = xs[0], item = getItem(id)
  const title = item?.t ?? clip(permissionQuestion(last.d.q), 60)
  const more = xs.length - 1
  return (
    <div role="listitem" data-done-row={id || last.d.decision}>
      <button type="button" onClick={() => setOpen(!open)} aria-expanded={open}
        className="flex w-full min-w-0 items-start gap-3 rounded-lg px-2 py-2.5 text-left transition-colors duration-120 hover:bg-accent">
        <ChevronRightIcon className={cn("mt-1 size-3.5 shrink-0 text-tertiary transition-transform duration-150", open && "rotate-90")} />
        <span className="flex min-w-0 flex-1 flex-col gap-0.5">
          <span className="flex min-w-0 items-baseline gap-2 type-body">{id && <ItemNo id={id} />}<span className="min-w-0 truncate">{title}</span></span>
          <span className="flex min-w-0 items-center gap-x-1.5 whitespace-nowrap type-footnote text-muted-foreground">
            <span className="shrink-0 text-tertiary">{WT[last.d.type]} ·</span><Outcome d={last.d} who={last.who} actor={last.actor} extra={last.extra} line />
            {more > 0 && <span className="shrink-0 text-tertiary">· {t("views:inbox.moreTimes", { count: more })}</span>}
          </span>
        </span>
        <span className="mt-0.5 shrink-0 type-footnote tabular-nums text-tertiary">{last.d.at ? hm(last.d.at) : last.d.tm}</span>
      </button>
      {open && <div className="anim-in mb-2 ml-[1.625rem] flex flex-col gap-3 border-l border-border pl-4 pt-1">
        {xs.map(({ d, who, actor, extra }) => {
          const isTarget = focusDecisionId === d.decision
          const focused = highlightedId === d.decision
          return (
          <div
            key={d.decision}
            ref={isTarget ? focusedRef : undefined}
            data-done-decision-id={d.decision}
            data-decision-focused={focused ? "true" : undefined}
            className={cn(
              "flex min-w-0 items-start gap-3 scroll-mt-6 rounded-md transition-shadow duration-300",
              focused && cn("-mx-2 px-2 py-1", FOCUSED_CARD_RING_CLS),
            )}
          >
            <div className="flex min-w-0 flex-1 flex-col gap-0.5">
              <div className="type-callout text-foreground/85 [overflow-wrap:anywhere] line-clamp-3">{permissionQuestion(d.q)}</div>
              <div className="flex min-w-0 flex-wrap items-center gap-x-1.5 type-footnote text-muted-foreground">
                <Outcome d={d} who={who} actor={actor} extra={extra} />
                {d.via && <span className="text-tertiary">· {t("views:inbox.via", { client: d.via })}</span>}
                <span className="tabular-nums text-tertiary">· {d.at ? hm(d.at) : d.tm}</span>
              </div>
            </div>
            {d.canUndo && <Button size="xs" variant="ghost" className="shrink-0 text-muted-foreground" onClick={() => undoDecision(d.decision)} data-undo-decision><RotateCcwIcon />{t("views:inbox.undo")}</Button>}
          </div>
          )
        })}
        {item && <Button size="xs" variant="ghost" className="-ml-2 w-fit text-muted-foreground" onClick={() => go("#/items/" + id)}>{t("views:inbox.openItem")}<ChevronRightIcon /></Button>}
      </div>}
    </div>
  )
}

export function InboxDone({
  focusDecisionId = null,
  highlightedId = focusDecisionId,
  onFocusLanded,
}: {
  focusDecisionId?: string | null
  highlightedId?: string | null
  onFocusLanded?: (id: string) => void
}) {
  useSettledVersion()
  useShellStore()
  const t = useT()
  const [, f] = useState(0)
  const [loading, setLoading] = useState(false)
  const appliedFocusRef = useRef<string | null>(null)
  const raw = done().sort((a, b) => b.at - a.at)
  const sysName = t("common:actor.kind.system")
  const ctx = {
    me: st.me,
    members: st.members,
    bots: st.bots,
    systemName: sysName,
    delegatedApprovalName: t("common:actor.delegatedApproval"),
    preauthorizedApprovalName: t("common:actor.preauthorizedApproval"),
  }
  const resolved = raw.map((d) => {
    const who = whoOf(d)
    const rawId = who === "lapsed" ? "system" : who === "steve" ? "steve" : (d.resolvedBy ?? "me")
    const actor = resolveActor(rawId, ctx)
    return { d, who, actor }
  })
  const disambig = disambiguateActors([
    ...st.members.map((m) => { const a = resolveActor(m.user_id, ctx); return { key: a.id ?? m.user_id, name: a.name, subtitle: a.subtitle, fallbackId: m.user_id } }),
    ...resolved.map(({ actor }) => ({ key: actor.id ?? actor.name, name: actor.name, subtitle: actor.subtitle, fallbackId: actor.id })),
  ])
  const all: Entry[] = resolved.map((x) => ({ ...x, extra: disambig.get(x.actor.id ?? x.actor.name) }))
  const hasFocus = !!focusDecisionId && all.some((x) => x.d.decision === focusDecisionId)
  useEffect(() => {
    if (!focusDecisionId) {
      appliedFocusRef.current = null
      return
    }
    if (!hasFocus || appliedFocusRef.current === focusDecisionId) return
    appliedFocusRef.current = focusDecisionId
    if (filter !== "all") {
      filter = "all"
      f((n) => n + 1)
    }
  }, [focusDecisionId, hasFocus])
  if (!all.length) return <Empty title={t("views:inbox.doneEmpty")} />
  async function more() {
    setLoading(true)
    try { await loadMoreSettled() } catch (e) { toast((e as Error).message) }
    finally { setLoading(false) }
  }
  const count = (w: Who) => all.filter((x) => x.who === w).length
  const keys = (["all", "you", "others", "steve", "lapsed"] as const).filter((k) => k === "all" || count(k) > 0)
  const label = (k: (typeof keys)[number]) => (k === "all" ? t("views:inbox.all") : t(`views:inbox.who.${k}`, { count: count(k) }))
  const cur = keys.includes(filter) ? filter : "all"
  const xs = all.filter((x) => cur === "all" || x.who === cur)
  /* by day, then by item within the day, in order of each item's latest decision */
  const days: [string, Map<string, Entry[]>][] = []
  for (const x of xs) {
    const day = x.d.at ? dayHeading(x.d.at) : ""
    let g = days[days.length - 1]
    if (!g || g[0] !== day) days.push((g = [day, new Map()]))
    const key = x.d.id || x.d.decision
    const list = g[1].get(key)
    if (list) list.push(x); else g[1].set(key, [x])
  }
  return <>
    {keys.length > 2 && <Chips className="mb-6" value={label(cur)} onChange={(v) => { filter = keys.find((k) => label(k) === v) ?? "all"; f((n) => n + 1) }} options={keys.map(label)} />}
    <div className="flex flex-col gap-6">
      {days.map(([day, items]) => (
        <section key={day} className="anim-in">
          {day && <SectionLabel className="mb-1 text-tertiary">{day}</SectionLabel>}
          <Group>{[...items].map(([id, g]) => <ItemDay key={id} id={g[0].d.id} xs={g} focusDecisionId={focusDecisionId} highlightedId={highlightedId} onFocusLanded={onFocusLanded} />)}</Group>
        </section>))}
    </div>
    {hasMoreSettled() && <Button className="mt-4" variant="outline" disabled={loading} onClick={() => void more()}>{t("views:inbox.loadMore")}</Button>}
    <div className="mt-4 type-footnote text-tertiary">{t("views:inbox.doneNote")}</div>
  </>
}
