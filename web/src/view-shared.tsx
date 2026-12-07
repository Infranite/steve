import { SessionIdentity } from "@/components/session-identity"
import { useItemState, useItemView } from "@/data/sync"
import { useTranscriptSelector } from "@/data/transcript"
import { botName, closedSt, closeRel, depsOpen, getItem, getSession, isKind, itemDisplayState, itemDisplayStatus, kindOf, st, tag, tagLabel, useItemRuntime, WACT, waitLine, type Item, type Sess } from "@/store"
import { doingStep } from "@/thread/live-activity"
import { roomLine } from "@/thread/transcript"
import { Button } from "@/components/ui/button"
import { Checkbox } from "@/components/ui/checkbox"
import { Field, FieldContent, FieldDescription, FieldLabel, FieldTitle } from "@/components/ui/field"
import { Progress } from "@/components/ui/progress"
import { RadioGroup, RadioGroupItem } from "@/components/ui/radio-group"
import { SelectContent, SelectItem, SelectTrigger, SelectValue, Select as UISelect } from "@/components/ui/select"
import { go, ItemNo, Meta, Pill, RelNote, StatusDot } from "@/ui"
import { ActorAvatar } from "@/components/actor-avatar"
import { isWorkflowChildItem, parentSubscriptionId } from "@/items-hierarchy"
import { cn } from "cn"
import { ANALYSIS_REPORT_UNREADABLE_KEY, analysisReportDotStatus, analysisReportLabelKey, closedAnalysisReportDisplay } from "@/analysis-report"
import { ChevronRightIcon, CornerDownRightIcon, FileTextIcon, GitBranchIcon, StarIcon } from "lucide-react"
import { memo, useLayoutEffect, useRef, useState, type CSSProperties, type ReactNode } from "react"
import { t as tr, useT } from "@/i18n"

/* the due presets the web writes are stored as these Chinese values; only their labels are translated */
const DUE_LABEL = { 无: "views:item.dueNone", "今天 18:00": "views:item.dueToday", 明天: "views:item.dueTomorrow", 周五: "views:item.dueFriday", 下周一: "views:item.dueNextMonday" } as const
/** the label of a stored due value, or the value itself when it is not a preset (a date the Hub wrote, say) */
export const dueLabel = (v: string): string => (v in DUE_LABEL ? String(tr(DUE_LABEL[v as keyof typeof DUE_LABEL])) : v)

/** the item's project as a link; items without one say so, since the work then happens in a scratch directory */
export function ProjectChip({ id, className, plain }: { id: string | null; className?: string; plain?: boolean }) {
  const p = st.projects.find((x) => x.id === id), t = useT()
  if (!p) return <span className={cn("inline-flex items-center gap-1", className)} data-project-chip="none">{t("shell:item.noProject")}</span>
  /* plain: inside a clickable row or card, where a nested link would be a control inside a control */
  if (plain) return <span title={p.name} className={cn("inline-flex min-w-0 items-center gap-1", className)} data-project-chip={p.id}><span className="truncate">{p.name}</span></span>
  return <a href={"#/projects/" + p.id} onClick={(e) => e.stopPropagation()} className={cn("inline-flex items-center gap-1 text-foreground/80 hover:text-foreground hover:underline", className)} data-project-chip={p.id}>{p.name}</a>
}

/** the system's picker. A toolbar filter by default (`sm`, the muted fill every control shares); `size="default"` for a
 *  form field; `quiet` for one that shows as plain text until hovered. `label` names it for assistive tech and tests. */
export function Select({ value, options, onChange, align = "start", testId, quiet, className, label, disabled, placeholder, size = "sm" }: { value: string; options: { v: string; l: ReactNode; disabled?: boolean }[]; onChange: (v: string) => void; align?: "start" | "end"; testId?: string; quiet?: boolean; className?: string; label?: string; disabled?: boolean; placeholder?: string; size?: "sm" | "default" }) {
  return (
    <UISelect items={Object.fromEntries(options.map((o) => [o.v, o.l]))} value={value || (placeholder ? null : value)} onValueChange={(v) => v != null && onChange(String(v))} disabled={disabled}>
      <SelectTrigger size={size} aria-label={label} className={cn("min-w-0 max-w-full rounded-lg font-normal", size === "default" ? "type-callout" : "type-footnote", quiet ? "steve-select-quiet -ml-px bg-transparent px-2 shadow-none! hover:bg-accent" : "text-foreground", className)} data-select={testId}><SelectValue placeholder={placeholder} className="min-w-0 overflow-hidden truncate" /></SelectTrigger>
      <SelectContent align={align === "end" ? "end" : "start"} className="min-w-44">{options.map((o) => <SelectItem key={o.v} value={o.v} disabled={o.disabled}>{o.l}</SelectItem>)}</SelectContent>
    </UISelect>
  )
}

export const selected = new Set<string>();

/** the count after a section heading's label, one step quieter than the label */
export const Count = ({ n }: { n: number }) => (n ? <span className="ml-2 font-normal tabular-nums text-tertiary/80">{n}</span> : null)

/** whether an item shows plan progress in a list row: open items with any plan, or finished items with unfinished
 * steps (worth a look). A dropped item's unfinished plan is expected and says nothing */
export function itemShowsPlan(i: Item): boolean {
  const total = i.planTotal ?? i.plan?.length ?? 0
  if (!total || i.st === "drop") return false
  if (!closedSt(i.st)) return true
  const done = i.planDone ?? i.plan?.filter((x) => x[1] === 1).length ?? 0
  return total > done || !!i.plan?.some((x) => x[1] !== 1)
}

/** plan progress as a count with a short bar; on a finished item only when steps were left open, which is worth a look */
export function PlanBar({ i, warn, className }: { i: Item; warn?: boolean; className?: string }) {
  const t = useT()
  const total = i.planTotal ?? i.plan?.length ?? 0
  const dn = i.planDone ?? i.plan?.filter((x) => x[1] === 1).length ?? 0
  if (!total) return null
  return (
    <span className={cn("inline-flex w-full items-center justify-end gap-1.5 whitespace-nowrap tabular-nums", warn && "text-attention", className)} title={t("shell:item.plan", { done: dn, total })} data-plan>
      <span className="text-right">{dn}/{total}</span>
      <Progress value={(dn / total) * 100} className={cn("flex w-8 shrink-0 [&_[data-slot=progress-track]]:h-1", warn ? "[&_[data-slot=progress-indicator]]:bg-attention" : "[&_[data-slot=progress-indicator]]:bg-foreground/60")} />
    </span>
  )
}

/** Pixel epsilon to ignore subpixel rounding differences when detecting horizontal overflow on live step text. */
const LIVE_STEP_OVERFLOW_EPSILON_PX = 1

type ListStepSlice = { text: string; concrete: boolean; full?: string }
const listStepEqual = (a: ListStepSlice, b: ListStepSlice) => a.text === b.text && a.concrete === b.concrete && a.full === b.full

function RunningStepPill({ step, full }: { step?: string; full?: string }) {
  const t = useT()
  const badge = t("views:item.listRunning")
  const textRef = useRef<HTMLSpanElement>(null)
  const [overflows, setOverflows] = useState(false)
  useLayoutEffect(() => {
    const el = textRef.current
    if (!el || !step) {
      setOverflows(false)
      return
    }
    const measure = () => setOverflows(el.scrollWidth > el.clientWidth + LIVE_STEP_OVERFLOW_EPSILON_PX)
    measure()
    if (typeof ResizeObserver === "undefined") return
    const ro = new ResizeObserver(measure)
    ro.observe(el)
    return () => ro.disconnect()
  }, [step])
  const hoverText = full ?? step
  return (
    <span
      className="inline-flex min-w-0 items-center gap-1.5 overflow-hidden type-callout"
      title={hoverText ? `${badge} · ${hoverText}` : badge}
      data-item-now
      data-item-live-step
    >
      <StatusDot s="run" className="size-1.5" />
      <span className="shrink-0 whitespace-nowrap font-medium text-blue">{badge}</span>
      {step ? (
        <span
          ref={textRef}
          className="steve-fade-end min-w-0 text-foreground/80"
          data-item-live-text
          data-overflow={overflows ? "" : undefined}
        >
          · {step}
        </span>
      ) : null}
    </span>
  )
}

function RunningSessionStep({ sid, sess, fallback }: { sid: string; sess: Sess; fallback?: string }) {
  const t = useT()
  const slice = useTranscriptSelector<ListStepSlice>(
    sid,
    (data) => {
      const turn = data?.turns.at(-1)?.ev
      if (!turn) return { text: "", concrete: false }
      const step = doingStep(turn)
      return { text: step.text, concrete: step.concrete, full: step.full }
    },
    listStepEqual,
    true,
  )
  const step = (sess.room ? roomLine(sess.room) : "")
    || (slice.concrete ? slice.text : "")
    || fallback
    || (sess.starting ? t("core:transcript.startingShort") : "")
    || slice.text
  const full = !sess.room && slice.concrete ? slice.full : undefined
  return <RunningStepPill step={step} full={full} />
}

/** one item in a list. Open items take two lines: the title with aligned metadata columns on the right (kind, project,
 *  plan, execution, time), then what it is doing now (plus due date and dependency chips). Finished and dropped items
 *  fold into one line, their outcome after the title. `proj` / `bot` / `kind` / `plan` off: omit that fixed column
 *  when the list is already scoped or no item has a value for it */
export const ItemRow = memo(function ItemRow({
  i,
  pick,
  proj = true,
  bot = true,
  kind: showKind = true,
  plan: showPlan = true,
  badge,
  depth = 0,
  childCount = 0,
  collapsed = false,
  onToggleCollapse,
  nestedUnderParent = false,
}: {
  i: Item
  pick?: () => void
  proj?: boolean
  bot?: boolean
  kind?: boolean
  plan?: boolean
  badge?: ReactNode
  depth?: number
  childCount?: number
  collapsed?: boolean
  onToggleCollapse?: () => void
  nestedUnderParent?: boolean
}) {
  const t = useT()
  const on = selected.has(i.id), closed = closedSt(i.st), w = i.wait
  const reportDisplay = closed ? closedAnalysisReportDisplay(itemDisplayState(i).kind, i.isAnalysisReport, i.analysisReport) : undefined
  const closedReport = reportDisplay?.kind === "report" ? reportDisplay.report : undefined
  const unreadableReport = reportDisplay?.kind === "unreadable"
  const executions = useItemRuntime(i.id)
  const work = useItemState(i.id)
  const displayStatus = itemDisplayStatus(i)
  const activeSessView = work.active
  const runningSess = (activeSessView?.status === "running" || activeSessView?.status === "starting")
    ? getSession(activeSessView.id)
    : i.ss.map(getSession).find((s) => s?.st === "run")
  const waitingSubtasks = !!i.waitingSubtasks && i.st !== "pause" && i.st !== "block" && i.st !== "prop"
  const activelyRunning = !closed && (work.running || !!i.dispatching || waitingSubtasks || i.phase === "closing")
  const hasPlan = itemShowsPlan(i)
  const dueChip = !closed && i.due ? <span className={cn("shrink-0 whitespace-nowrap", /今天/.test(i.due) && "text-foreground/80")} data-item-due>{t("shell:item.due", { due: dueLabel(i.due) })}</span> : null
  const parentId = i.parent?.item
  const parentView = useItemView(parentSubscriptionId(parentId, { closed, nestedUnderParent }))
  const parentTitle = parentView?.title ?? ""
  const workflowChild = isWorkflowChildItem(i)
  const parentLabel = parentId
    ? (parentTitle
        ? t(workflowChild ? "shell:item.belongsToNamed" : "shell:item.forkedFromNamed", { id: parentId, title: parentTitle })
        : t(workflowChild ? "shell:item.belongsTo" : "shell:item.forkedFrom", { id: parentId }))
    : ""
  const extra = [
    i.ss.length > 1 && <span key="ss" className="shrink-0 whitespace-nowrap">{t("shell:item.sessions", { count: i.ss.length })}</span>,
    (i.queued ?? i.q.length) > 0 && <span key="q" className="shrink-0 whitespace-nowrap">{t("shell:item.queued", { count: i.queued ?? i.q.length })}</span>,
    !nestedUnderParent && parentId && (
      <a
        key="p"
        href={"#/items/" + parentId}
        title={parentLabel}
        onClick={(e) => e.stopPropagation()}
        onKeyDown={(e) => e.stopPropagation()}
        data-item-parent-link={parentId}
        data-item-parent-kind={workflowChild ? "workflow" : "fork"}
        className="inline-flex min-w-0 max-w-[var(--steve-item-parent-max-w)] shrink items-center gap-1 whitespace-nowrap text-muted-foreground hover:text-foreground hover:underline"
      >
        {workflowChild ? <CornerDownRightIcon className="size-3 shrink-0" /> : <GitBranchIcon className="size-3 shrink-0" />}
        <span className="min-w-0 truncate">{parentLabel}</span>
      </a>
    ),
    !nestedUnderParent && !parentId && i.parent?.s && (
      <a
        key="p"
        href={"#/sessions/" + i.parent.s}
        onClick={(e) => e.stopPropagation()}
        onKeyDown={(e) => e.stopPropagation()}
        data-item-parent-session={i.parent.s}
        className="inline-flex shrink-0 items-center gap-1 whitespace-nowrap text-muted-foreground hover:text-foreground hover:underline"
      >
        <GitBranchIcon className="size-3 shrink-0" />
        <span>{t("shell:item.forkedFromSession")}</span>
      </a>
    ),
    /* an open item names what it is still waiting for; once nothing is in its way the relation is history and stays on the item page */
    !closed && depsOpen(i).length > 0 && <span key="d" className="shrink-0 whitespace-nowrap" title={depsOpen(i).map((d) => `${d} ${getItem(d)?.t ?? ""}`).join("\n")} data-waits-on>{depsOpen(i).length > 1 ? t("shell:item.waitsOnMany", { id: depsOpen(i)[0], count: depsOpen(i).length }) : t("shell:item.waitsOn", { id: depsOpen(i)[0] })}</span>,
  ].filter(Boolean)
  /* a list row carries one tag, its kind, as quiet text (colour stays for status); the rest are in its hover title and
   * on the item page */
  const kind = kindOf(i) ? tag(kindOf(i)!) : undefined
  const others = (i.tags ?? []).map(tag).filter((x) => x && !isKind(x)).map((x) => tagLabel(x!))
  const side = (
    <span className="col-start-4 row-start-1 flex h-[calc(22px*var(--type-scale))] shrink-0 items-center gap-2.5 pl-2 type-footnote text-muted-foreground" data-item-side>
      {showKind && (
        <span data-item-col="kind" className="inline-flex shrink-0 items-center overflow-hidden">
          {kind && <span className="min-w-0 truncate text-tertiary" title={[kind.name, ...others].join(" · ")} data-kind={kind.name}>{kind.name}</span>}
        </span>
      )}
      {proj && (
        <span data-item-col="project" className="inline-flex shrink-0 items-center overflow-hidden">
          {i.project ? <ProjectChip id={i.project} plain className="min-w-0 max-w-full" /> : null}
        </span>
      )}
      {showPlan && (
        <span data-item-col="plan" className="inline-flex shrink-0 items-center justify-end">
          {hasPlan ? <PlanBar i={i} warn={closed} /> : null}
        </span>
      )}
      <span data-item-col="exec" className="inline-flex shrink-0 items-center gap-1 whitespace-nowrap">
        {executions.length > 0 ? (
          <>
            <SessionIdentity session={executions[0]} compact={bot ? "face" : "harness"} />
            {executions.length > 1 && (
              <span className="shrink-0 tabular-nums" title={executions.map((s) => [botName(s.b), s.h ?? t("core:unknownHarness"), s.m ?? t("core:unknownModel")].join(" · ")).join("\n")}>
                +{executions.length - 1}
              </span>
            )}
          </>
        ) : bot && i.b ? (
          <ActorAvatar actorId={i.b} size={18} className="inline-flex" />
        ) : null}
      </span>
      <span data-item-col="time" className="inline-flex shrink-0 items-center justify-end whitespace-nowrap text-right tabular-nums text-tertiary">{i.up}</span>
    </span>
  )
  return (
    <div
      role="button"
      tabIndex={0}
      onClick={() => (pick ? pick() : go("#/items/" + i.id))}
      onKeyDown={(e) => { if (e.target === e.currentTarget && e.key === "Enter") go("#/items/" + i.id) }}
      data-item-row={i.id}
      data-item-status={displayStatus}
      data-item-running={activelyRunning || undefined}
      data-item-depth={depth > 0 ? depth : undefined}
      data-dense={closed || undefined}
      style={depth > 0 ? ({ "--item-depth": depth } as CSSProperties) : undefined}
      className={cn("group relative grid w-full cursor-pointer grid-cols-[auto_auto_minmax(0,1fr)_auto] items-center gap-x-2.5 rounded-lg px-2 transition-colors duration-120 hover:bg-accent", closed ? "py-1.5" : "py-2.5", pick && on && "bg-blue/10 hover:bg-blue/10")}
    >
      {depth > 0 && <span aria-hidden data-item-guide className="pointer-events-none absolute inset-y-1 w-px bg-border/80" />}
      <span className="col-start-1 row-start-1 flex h-[calc(22px*var(--type-scale))] items-center justify-center" data-row-indicator>
        {pick ? (
          <Checkbox checked={on} aria-label={t("shell:item.select", { id: i.id })} data-pick={i.id} />
        ) : closedReport ? (
          closedReport.state === "done"
            ? <StatusDot s="done" />
            : <FileTextIcon className="size-3.5 text-muted-foreground" strokeWidth={2} aria-hidden />
        ) : unreadableReport ? (
          <FileTextIcon className="size-3.5 text-muted-foreground" strokeWidth={2} aria-hidden />
        ) : (
          <StatusDot s={displayStatus === "run" && !activelyRunning ? "prop" : displayStatus} />
        )}
      </span>
      <ItemNo id={i.id} className="col-start-2 row-start-1 inline-flex h-[calc(22px*var(--type-scale))] min-w-[7.5ch] items-center" />
      <div className="col-start-3 row-start-1 flex min-h-[calc(22px*var(--type-scale))] min-w-0 items-center gap-2">
        <span className={cn("min-w-0 truncate type-body", closed ? "text-foreground/85" : "font-medium")} data-item-title>{i.t}</span>
        {i.titleFallback && <Pill tone="attention" data-title-fallback>{t("views:item.fallbackBadge")}</Pill>}
        {i.star && <StarIcon className="size-3.5 shrink-0 fill-current text-tertiary" />}
        {i.pri === "high" && !closed && <span className="inline-flex h-5 shrink-0 items-center whitespace-nowrap rounded-md bg-attention/12 px-1.5 type-footnote font-medium text-attention" data-item-pri="high">{t("shell:item.high")}</span>}
        {badge}
        {childCount > 0 && onToggleCollapse && (
          <button
            type="button"
            aria-expanded={!collapsed}
            aria-label={t(collapsed ? "shell:item.toggleChildrenExpand" : "shell:item.toggleChildrenCollapse", { id: i.id })}
            data-item-children-toggle={i.id}
            data-children-collapsed={collapsed || undefined}
            onClick={(e) => { e.stopPropagation(); onToggleCollapse() }}
            onKeyDown={(e) => e.stopPropagation()}
            className="inline-flex h-5 shrink-0 cursor-pointer items-center gap-1 whitespace-nowrap rounded-md bg-muted/80 px-1.5 type-footnote font-medium tabular-nums text-muted-foreground hover:bg-accent hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring/50"
          >
            <ChevronRightIcon className={cn("size-3 shrink-0 transition-transform duration-180", !collapsed && "rotate-90")} aria-hidden />
            <span>{t("shell:item.childrenCount", { count: childCount })}</span>
          </button>
        )}
        {closed && !reportDisplay && i.progress && <span className="min-w-0 shrink-[2] truncate type-footnote text-muted-foreground" data-item-now data-item-closed-now>{i.progress}</span>}
      </div>
      {side}
      {closedReport && (
        <Meta one className="col-span-2 col-start-3 mt-0.5">
          <span
            className="inline-flex min-w-0 items-center gap-1.5 truncate type-footnote text-muted-foreground"
            data-analysis-report-state={closedReport.state}
            title={t(analysisReportLabelKey(closedReport))}
          >
            <StatusDot s={analysisReportDotStatus(closedReport.state)} className="size-1.5" />
            <span className="truncate">{t(analysisReportLabelKey(closedReport))}</span>
          </span>
        </Meta>
      )}
      {unreadableReport && (
        <Meta one className="col-span-2 col-start-3 mt-0.5">
          <span
            className="inline-flex min-w-0 items-center gap-1.5 truncate rounded bg-muted/80 px-1.5 py-px type-label text-muted-foreground"
            data-analysis-report-state="unreadable"
            title={t(ANALYSIS_REPORT_UNREADABLE_KEY)}
          >
            <StatusDot s="idle" className="size-1.5" />
            <span className="truncate">{t(ANALYSIS_REPORT_UNREADABLE_KEY)}</span>
          </span>
        </Meta>
      )}
      {/* a card waiting on you says what it asks and takes you to it; otherwise the row says what is going on now */}
      {!closed && w && (
        <div className="col-span-2 col-start-3 mt-0.5 flex min-w-0 items-center gap-2">
          <Meta one className="min-w-0 flex-1 overflow-hidden [&>*:first-child]:min-w-0 [&>*:first-child]:truncate"><span className="type-callout text-foreground/80" data-item-wait={w.type}>{waitLine(w)}{i.waits.length > 1 && <span className="text-muted-foreground">{t("shell:item.andMore", { count: i.waits.length })}</span>}</span>{dueChip}{extra}</Meta>
          {!pick && <Button size="xs" variant="outline" className="shrink-0" onClick={(e) => { e.stopPropagation(); go("#/items/" + i.id) }} data-item-wait-go={i.id}>{t("shell:item.goAct", { act: WACT[w.type] ?? t("shell:item.handle") })}</Button>}
        </div>
      )}
      {!closed && !w && (activelyRunning || i.progress || dueChip || extra.length > 0) && (
        <Meta one className="col-span-2 col-start-3 mt-0.5">
          {activelyRunning ? (
            runningSess
              ? <RunningSessionStep sid={runningSess.id} sess={runningSess} fallback={i.progress} />
              : <RunningStepPill step={i.dispatching ? t("views:itemState.dispatching") : waitingSubtasks ? t("views:itemState.waitingSubtasks") : i.progress} />
          ) : (
            i.progress && <span className="min-w-0 truncate type-callout" data-item-now>{i.progress}</span>
          )}
          {dueChip}
          {extra}
        </Meta>
      )}
      {i.rel && i.rel.tone !== "ok" && <RelNote rel={i.rel} className="col-span-2 col-start-3 mt-1" onClose={i.rel.tone === "fail" ? () => closeRel(i) : undefined} />}
    </div>
  )
})

export const ItemRowExport = ItemRow


/* ═════════ dialogs ═════════ */
/* shadcn “choice card”: RadioGroup + FieldLabel wrapping a horizontal Field */
export function ChoiceCards<T extends string>({ value, onChange, options, cols = 2 }: { value: T; onChange: (v: T) => void; options: { v: T; t: string; d?: string; test?: string }[]; cols?: number }) {
  return (
    <RadioGroup value={value} onValueChange={(v) => onChange(v as T)} className={cn("gap-2", cols === 2 ? "grid-cols-2" : "grid-cols-1")}>
      {options.map((o) => (
        <FieldLabel key={o.v} htmlFor={"cc-" + o.v} className="rounded-xl! has-data-checked:border-blue! has-data-checked:bg-blue/5!" data-mode={o.test ?? o.v}>
          <Field orientation="horizontal" className="p-3.5!">
            <FieldContent><FieldTitle className="type-callout font-medium">{o.t}</FieldTitle>{o.d && <FieldDescription className="type-footnote">{o.d}</FieldDescription>}</FieldContent>
            <RadioGroupItem value={o.v} id={"cc-" + o.v} />
          </Field>
        </FieldLabel>
      ))}
    </RadioGroup>
  )
}
