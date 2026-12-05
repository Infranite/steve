import { getItem } from "@/store"
/* 信号: external events and what the flows did with them (signals-automation.md §9, prototype SignalsView) */
import { useEffect, useMemo, useRef, useState } from "react"
import { ArrowRightIcon, ChevronRightIcon, FileIcon, ListTreeIcon, RadioIcon, WorkflowIcon } from "lucide-react"
import { Button } from "@/components/ui/button"
import { Collapsible, CollapsibleContent, CollapsibleTrigger } from "@/components/ui/collapsible"
import { Page, Group, Segmented, Chips, StatusDot, Empty, go, SearchField, ConnectPrompt } from "@/ui"
import { cn } from "@/lib/utils"
import { st, tm, toast, botName, useShellStore } from "@/store"
import { flowApi, errText, sourceLabel, SOURCE_LABEL, type Signal, type SignalDetail } from "@/api/flow"
import { useHubQuery } from "@/data/use-hub-query"
import { HubError } from "@/api"
import { WORKSPACE_SETTING_DEFAULTS } from "@/gen"
import { useRuntimeSetupHref } from "@/runtime-access"
import { srcIcon, Json, Failed, Clamp, ms, RUN_STATUS } from "@/auto/common"
import {
  DEFAULT_OPEN_GROUPS,
  isSignalGroupKey,
  repairActionKey,
  repairHrefFor,
  signalDotOf,
  signalGroupOf,
  signalInlineReason,
  signalRowKey,
  signalStatsOf,
  visibleOutcomeGroups,
  type SignalGroupKey,
} from "@/auto/outcome-model"
import { partyActor } from "@/actor"
import { ActorAvatar } from "@/components/actor-avatar"
import { t, useT } from "@/i18n"

type Mode = "outcome" | "source"
/* the range as the API takes it */
type Range = "today" | "7d"
/* page state survives leaving and coming back, like the prototype's module-level filters */
let mode: Mode = "outcome", range: Range = "today", query = ""
const openGroups = new Set<string>(DEFAULT_OPEN_GROUPS)

/** `#/signals?e=<id>`: the signal to open and scroll to */
const focusOf = () => new URLSearchParams(location.hash.split("?")[1] ?? "").get("e")
/** `#/signals?g=<group>`: an outcome group to expand and scroll to */
const focusGroupOf = (): SignalGroupKey | null => {
  const g = new URLSearchParams(location.hash.split("?")[1] ?? "").get("g")
  return isSignalGroupKey(g) ? g : null
}

export function SignalsView({ embedded = false }: { embedded?: boolean } = {}) {
  useShellStore()
  const t = useT(), [, force] = useState(0), r = () => force((x) => x + 1)
  const focus = focusOf()
  const focusGroup = focusGroupOf()
  if (focus && range === "today") range = "7d"
  const [q, setQ] = useState(query)
  useEffect(() => { const h = setTimeout(() => { query = q; r() }, 300); return () => clearTimeout(h) }, [q])
  const L = useHubQuery(["flow", "signals", range, query], () => flowApi.signals({ range, q: query }), { events: ["signal", "run"], debounceMs: 300 })
  /* whether anything can send signals yet: an empty page says what to do about it */
  const src = useHubQuery(["flow", "sources-safe"], () => flowApi.sources().catch(() => null), { events: ["signal"], debounceMs: 300 })
  const connected = src.data ? src.data.some((s) => s.source !== "im" && s.connections.length > 0) : true
  const [row, setRow] = useState<string | null>(null)
  const stats = useMemo(() => (L.data ? signalStatsOf(L.data) : null), [L.data])
  const groups = useMemo(() => {
    const xs = L.data?.items ?? []
    if (mode === "outcome") {
      return visibleOutcomeGroups(xs, stats).map((g) => ({
        key: g.key as string,
        label: t(`misc:signals.group.${g.key}`),
        items: g.items,
        totalCount: g.totalCount,
        outcomeFilter: g.outcomeFilter,
        needsFetch: g.needsFetch,
      }))
    }
    return [...new Set(xs.map((s) => s.source))]
      .sort((a, b) => Object.keys(SOURCE_LABEL).indexOf(a) - Object.keys(SOURCE_LABEL).indexOf(b))
      .map((s) => {
        const items = xs.filter((x) => x.source === s)
        return {
          key: s,
          label: sourceLabel(s),
          items,
          totalCount: items.length,
          outcomeFilter: null as string | null,
          needsFetch: false,
        }
      })
      .filter((g) => g.totalCount > 0)
  }, [L.data, mode, stats, t])
  /* open the linked signal once it is loaded */
  const done = useRef<string | null>(null)
  useEffect(() => {
    if (!focus || !L.data || done.current === focus) return
    const s = L.data.items.find((x) => x.id === focus); if (!s) return
    done.current = focus
    const g = signalGroupOf(s)
    if (mode === "outcome") openGroups.add(g)
    setRow(signalRowKey(s)); r()
    setTimeout(() => document.querySelector(`[data-sig-id="${CSS.escape(focus)}"]`)?.scrollIntoView({ block: "center" }), 250)
  }, [focus, L.data])
  /* open the linked outcome group (`#/signals?g=blocked` / `?g=failed`) */
  const doneGroup = useRef<string | null>(null)
  useEffect(() => {
    if (!focusGroup || !L.data || doneGroup.current === focusGroup) return
    doneGroup.current = focusGroup
    mode = "outcome"
    openGroups.add(focusGroup)
    r()
    setTimeout(() => document.querySelector(`[data-sig-group="${CSS.escape(focusGroup)}"]`)?.scrollIntoView({ block: "start" }), 200)
  }, [focusGroup, L.data])

  if (L.error && !L.data) return <Failed title={embedded ? "" : t("misc:signals.title")} msg={errText(L.error)} retry={() => void L.reload()} />
  /* nothing has ever been connected and nothing came in: no filters to show, only the way to start */
  const hasAny = (stats?.total ?? 0) > 0 || (L.data?.items.length ?? 0) > 0
  const bare = !connected && L.data && !hasAny && !query
  const modeSeg = <Segmented size={embedded ? "sm" : undefined} label={t("misc:signals.title")} value={mode} onChange={(v) => { mode = v; r() }} options={[["outcome", t("misc:signals.byOutcome")], ["source", t("misc:signals.bySource")]] as const} />
  const body = (
    <>
      {!bare && <div className="mb-6 flex flex-wrap items-center gap-2" data-auto-signals={embedded ? "" : undefined}>
        <SearchField className="basis-full sm:basis-0 sm:flex-1" aria-label={t("misc:signals.search")} placeholder={t("misc:signals.searchPlaceholder")} value={q} onChange={(e) => setQ(e.target.value)} data-sig-search />
        {/* Chips shows its values, so they are the labels here and map back to the range */}
        <Chips value={rangeLabel(range)} onChange={(v) => { range = v === rangeLabel("today") ? "today" : "7d"; r() }} options={[rangeLabel("today"), rangeLabel("7d")]} />
        {embedded && modeSeg}
      </div>}
      {bare ? <ConnectPrompt icon={<RadioIcon />} title={t("misc:signals.empty.connectTitle")} sub={t("misc:signals.empty.connectSub")} data-sig-connect
          action={<><Button size="sm" onClick={() => go("#/settings/connections/accounts")}>{t("misc:signals.empty.connect")}</Button><Button size="sm" variant="ghost" className="text-muted-foreground" onClick={() => go("#/auto/rules")}>{t("misc:signals.empty.toAuto")}</Button></>} />
        : L.data && !hasAny && <Empty title={query ? t("misc:signals.empty.noMatch") : range === "today" ? t("misc:signals.empty.today") : t("misc:signals.empty.week")}
          sub={query ? undefined : range === "today" ? t("misc:signals.empty.todaySub") : undefined}
          action={!query && range === "today" ? <Button variant="outline" onClick={() => { range = "7d"; r() }} data-sig-week>{t("misc:signals.empty.seeWeek")}</Button> : undefined} />}
      <div key={mode} className="flex flex-col gap-6 anim-in">
        {groups.map((g) => (
          <SignalGroupSection
            key={g.key}
            gk={g.key}
            gl={g.label}
            items={g.items}
            totalCount={g.totalCount}
            outcomeFilter={g.outcomeFilter}
            needsFetch={g.needsFetch}
            mode={mode}
            range={range}
            query={query}
            open={mode === "source" || openGroups.has(g.key)}
            onOpenChange={(o) => { o ? openGroups.add(g.key) : openGroups.delete(g.key); r() }}
            row={row}
            setRow={setRow}
            reload={() => void L.reload()}
          />
        ))}
      </div>
    </>
  )
  if (embedded) return <div>{body}</div>
  return (
    <Page title={t("misc:signals.title")} sub={t("misc:signals.sub")} max={760}
      toolbar={bare ? undefined : modeSeg}>
      {body}
    </Page>
  )
}

function SignalGroupSection({
  gk, gl, items, totalCount, outcomeFilter, needsFetch, mode: viewMode, range: viewRange, query: viewQuery, open, onOpenChange, row, setRow, reload,
}: {
  gk: string
  gl: string
  items: Signal[]
  totalCount: number
  outcomeFilter: string | null
  needsFetch: boolean
  mode: Mode
  range: Range
  query: string
  open: boolean
  onOpenChange: (o: boolean) => void
  row: string | null
  setRow: (k: string | null) => void
  reload: () => void
}) {
  const t = useT()
  const fetchFiltered = open && needsFetch && !!outcomeFilter
  const extra = useHubQuery(
    ["flow", "signals", viewRange, viewQuery, "outcome", outcomeFilter],
    () => flowApi.signals({ range: viewRange, q: viewQuery, outcome: outcomeFilter! }),
    { enabled: fetchFiltered, events: ["signal", "run"], debounceMs: 300 },
  )
  const visibleItems = fetchFiltered && extra.data ? extra.data.items : items
  const byG = groupRows(visibleItems)
  const reloadBoth = () => {
    reload()
    if (fetchFiltered) void extra.reload()
  }
  return (
    <Collapsible open={open} onOpenChange={onOpenChange}>
      <CollapsibleTrigger className="group/sg mb-2 flex w-full items-center gap-1.5 text-left" data-sig-group={gk}>
        <ChevronRightIcon className="size-3.5 text-muted-foreground transition-transform duration-180 ease-(--ease-out) group-aria-expanded/sg:rotate-90" aria-hidden />
        <span className="type-label text-muted-foreground group-hover/sg:text-foreground">{gl}</span>
        <span className="type-footnote tabular-nums text-muted-foreground">{totalCount}</span>
      </CollapsibleTrigger>
      <CollapsibleContent>
        {fetchFiltered && !extra.data && extra.loading ? (
          <div className="px-2 py-2 type-footnote text-muted-foreground">{t("misc:signals.loading")}</div>
        ) : fetchFiltered && extra.error && !extra.data ? (
          <div className="px-2 py-2 type-footnote text-destructive">{errText(extra.error)}</div>
        ) : (
          <Group>
            {byG.map((g) => (
              <SignalRow
                key={signalRowKey(g[0])}
                g={g}
                groupLabel={viewMode === "outcome" ? gl : undefined}
                open={row === signalRowKey(g[0])}
                onOpen={(o) => setRow(o ? signalRowKey(g[0]) : null)}
                reload={reloadBoth}
              />
            ))}
          </Group>
        )}
      </CollapsibleContent>
    </Collapsible>
  )
}

/* one row per (group, outcome[, skip_reason|blocker]): a batch of identical alerts reads as one line */
function groupRows(xs: Signal[]) {
  const m = new Map<string, Signal[]>()
  for (const s of xs) { const k = signalRowKey(s); m.set(k, [...(m.get(k) ?? []), s]) }
  return [...m.values()]
}

function SignalRow({ g, groupLabel, open, onOpen, reload }: { g: Signal[]; groupLabel?: string; open: boolean; onOpen: (o: boolean) => void; reload: () => void }) {
  const t = useT(), s0 = g[0], many = g.length > 1, Ic = srcIcon(s0.source)
  const inlineReason = signalInlineReason(s0, groupLabel)
  return (
    <Collapsible open={open} onOpenChange={onOpen}>
      <CollapsibleTrigger className="flex w-full items-start gap-3 rounded-lg px-2 py-2.5 text-left transition-colors hover:bg-accent" data-sig-row={s0.group_key ?? s0.id} data-sig-id={s0.id}>
        <Ic className="mt-0.5 size-4 shrink-0 text-muted-foreground" strokeWidth={1.5} aria-label={sourceLabel(s0.source)} />
        <span className="min-w-0 flex-1">
          <span className="block truncate type-body">{many ? s0.group_label || s0.group_key : s0.summary}{many && <span className="ml-1.5 type-footnote tabular-nums text-muted-foreground">{t("misc:signals.count", { count: g.length })}</span>}</span>
          {inlineReason && (
            <span
              className={cn(
                "mt-0.5 block truncate type-footnote",
                s0.outcome === "failed" ? "text-destructive/85" : s0.outcome === "blocked" ? "text-attention" : "text-muted-foreground",
              )}
              data-sig-inline-reason
            >
              {inlineReason}
            </span>
          )}
        </span>
        {mode === "source" ? <span className="mt-0.5 hidden items-center gap-1.5 type-footnote text-muted-foreground sm:inline-flex"><StatusDot s={signalDotOf(s0.outcome)} />{s0.outcome_label}</span>
          : !many && s0.actor && <span className="mt-0.5 hidden max-w-44 items-center gap-1.5 type-footnote text-muted-foreground sm:inline-flex"><ActorAvatar actor={partyActor({ id: s0.actor.party_id, name: s0.actor.name })} size={16} tooltip={false} /><span className="truncate">{s0.actor.name}</span></span>}
        <span className="mt-0.5 w-16 shrink-0 text-right type-footnote tabular-nums text-muted-foreground">{tm(s0.received)}</span>
      </CollapsibleTrigger>
      <CollapsibleContent data-sig-detail={s0.id}>
        <SignalDetailBox g={g} reload={reload} />
      </CollapsibleContent>
    </Collapsible>
  )
}

const keepDays = () => st.settings.keepRaw || WORKSPACE_SETTING_DEFAULTS.keepRaw
const rangeLabel = (r: Range) => (r === "today" ? t("misc:signals.today") : t("misc:signals.week"))
function SignalDetailBox({ g, reload }: { g: Signal[]; reload: () => void }) {
  const t = useT(), s0 = g[0], many = g.length > 1
  const runtimeSetupHref = useRuntimeSetupHref(s0.outcome === "blocked")
  const [raw, setRaw] = useState<{ v?: unknown; gone?: boolean; err?: string } | null>(null)
  const [runs, setRuns] = useState<SignalDetail["runs"] | null>(null), [showRuns, setShowRuns] = useState(false)
  const [busy, setBusy] = useState(false)
  const toggleRaw = async () => {
    if (raw) { setRaw(null); return }
    if (!s0.raw_available) { setRaw({ gone: true }); return }
    try { setRaw({ v: (await flowApi.raw(s0.id)).payload }) } catch (e) { setRaw(e instanceof HubError && e.status === 410 ? { gone: true } : { err: errText(e) }) }
  }
  const toggleRuns = async () => {
    if (showRuns) { setShowRuns(false); return }
    setShowRuns(true)
    try { const ds = await Promise.all(g.slice(0, 10).map((x) => flowApi.signal(x.id))); setRuns(ds.flatMap((d) => d.runs)) } catch (e) { toast(errText(e)); setShowRuns(false) }
  }
  const fix = async (action: "remind" | "ignore" | "to_item") => {
    setBusy(true)
    try {
      const res = await flowApi.correct(s0.id, action, "group")
      const cs = res.changeset_id
      const msg = action === "to_item" ? (res.item_id ? t("misc:signals.itemCreatedId", { id: res.item_id }) : t("misc:signals.itemCreated")) : action === "remind" ? t("misc:signals.remindSet") : t("misc:signals.ignoreSet")
      toast(msg, cs ? { action: { label: t("misc:signals.undo"), onClick: () => void flowApi.undoConfig(cs).then(() => { toast(t("misc:signals.undone")); reload() }, (e) => toast(errText(e))) } } : res.item_id ? { action: { label: t("misc:signals.view"), onClick: () => go("#/items/" + res.item_id) } } : undefined)
      reload()
    } catch (e) { toast(errText(e)) } finally { setBusy(false) }
  }
  const who = s0.handled_by ? botName(s0.handled_by) : ""
  const item = s0.work_item_id ? getItem(s0.work_item_id) : undefined
  const detailReason = s0.reason || (s0.outcome === "blocked" ? s0.outcome_label : "")
  const metaParts = [
    !many ? s0.actor?.name : null,
    !many ? s0.connection?.name : null,
    !many && (s0.actor || s0.connection) ? sourceLabel(s0.source) : null,
    s0.outcome === "ignored" && s0.skip_reason ? t(`misc:signals.skipReason.${s0.skip_reason}`) : null,
  ].filter(Boolean)
  const LINK = "inline-flex items-center gap-1 type-footnote hover:text-foreground"
  return (
    <div className="flex flex-col gap-2.5 px-2 pb-4 pl-9 type-callout text-muted-foreground">
      {many && <div className="max-h-48 overflow-y-auto border-l pl-3">{g.map((x) => <div key={x.id} className="flex gap-2 py-0.5 text-foreground"><span className="min-w-0 flex-1 truncate">{x.summary}</span><span className="shrink-0 tabular-nums text-muted-foreground">{tm(x.received)}</span></div>)}</div>}
      {metaParts.length > 0 && <div className="type-footnote" data-sig-skip-reason={s0.skip_reason ?? undefined}>{metaParts.join(" · ")}</div>}
      {detailReason && <div className={cn("flex min-w-0 gap-1", s0.outcome === "failed" && "text-destructive", s0.outcome === "blocked" && "text-attention")} data-sig-reason>{who && <span className="shrink-0 text-foreground">{t("misc:signals.who", { who })}</span>}<Clamp text={detailReason} /></div>}
      {s0.outcome === "blocked" && (
        <a href={repairHrefFor(s0.blocker, runtimeSetupHref)} className="inline-flex items-center gap-1 self-start type-footnote text-attention hover:underline" data-sig-repair>
          <span>{t(`misc:signals.repair.${repairActionKey(s0.blocker)}`)}</span>
          <ArrowRightIcon className="size-3 shrink-0" aria-hidden />
        </a>
      )}
      {s0.work_item_id && <a href={"#/items/" + s0.work_item_id} className="group inline-flex min-w-0 items-center gap-1.5 self-start text-blue" data-sig-item><span className="font-mono type-footnote steve-link">{s0.work_item_id}</span><span className="truncate steve-link">{item?.t ?? ""}</span><ArrowRightIcon className="size-3 shrink-0" aria-hidden /></a>}
      <div className="flex flex-wrap items-center gap-x-4 gap-y-1">
        {s0.flow && <a href={s0.flow.kind === "schedule" ? "#/auto/schedules" : "#/auto/rule/" + s0.flow.id} className={LINK} data-sig-flow><WorkflowIcon className="size-3.5" aria-hidden />{s0.flow.kind === "schedule" ? t("misc:signals.bySchedule", { name: s0.flow.name }) : t("misc:signals.byFlow", { name: s0.flow.name })}</a>}
        {s0.flow && <button type="button" className={LINK} onClick={() => void toggleRuns()} aria-expanded={showRuns} data-sig-runs><ListTreeIcon className="size-3.5" aria-hidden />{showRuns ? t("misc:signals.runsHide") : t("misc:signals.runs")}</button>}
        <button type="button" className={LINK} onClick={() => void toggleRaw()} aria-expanded={!!raw} data-raw={s0.id}><FileIcon className="size-3.5" aria-hidden />{raw ? t("misc:signals.rawHide") : t("misc:signals.rawShow")}<span className="text-tertiary">{t("misc:signals.keep", { count: Number(keepDays()) })}</span></button>
      </div>
      {showRuns && (runs ? <RunSteps runs={runs} /> : <div className="type-footnote">{t("misc:signals.loading")}</div>)}
      {raw && (raw.gone ? <div className="type-footnote" data-raw-gone>{t("misc:signals.rawGone")}</div> : raw.err ? <div className="type-footnote text-destructive">{raw.err}</div> : <Json v={raw.v} className="max-h-72" />)}
      <div className="flex flex-wrap items-center gap-1.5 pt-1"><span className="mr-1 type-footnote">{many ? t("misc:signals.wrongGroup") : t("misc:signals.wrong")}</span>
        <Button size="xs" variant="outline" disabled={busy} onClick={() => void fix("remind")} data-fix="remind">{t("misc:signals.remind")}</Button>
        <Button size="xs" variant="outline" disabled={busy} onClick={() => void fix("ignore")} data-fix="ignore">{t("misc:signals.ignore")}</Button>
        {!s0.work_item_id && <Button size="xs" variant="outline" disabled={busy} onClick={() => void fix("to_item")} data-fix="to_item">{t("misc:signals.toItem")}</Button>}
      </div>
    </div>
  )
}

/** the runs that handled a signal, each step with its branch and output */
export function RunSteps({ runs }: { runs: SignalDetail["runs"] }) {
  const t = useT()
  /* steps name their node by id (t, f, b…); the flow's graph has the titles you gave them */
  const [titles, setTitles] = useState<Record<string, Record<string, string>>>({})
  const ids = [...new Set(runs.map((r) => r.flow_id))].join(",")
  useEffect(() => {
    let live = true
    for (const id of ids ? ids.split(",") : []) flowApi.flow(id).then((f) => live && setTitles((x) => ({ ...x, [id]: Object.fromEntries(f.graph.nodes.map((n) => [n.id, n.title])) })), () => {})
    return () => { live = false }
  }, [ids])
  if (!runs.length) return <div className="mt-1.5 type-footnote">{t("misc:signals.noRuns")}</div>
  return (
    <div className="mt-1.5 flex flex-col gap-3" data-run-steps>
      {runs.map((run) => (
        <div key={run.id} className="rounded-lg bg-muted/60 px-3 py-2.5">
          <div className="mb-1 flex items-center gap-1.5 type-footnote"><StatusDot s={RUN_STATUS[run.status]?.[1] ?? "idle"} /><span className="text-foreground">{RUN_STATUS[run.status]?.[0] ?? run.status}</span><span>· v{run.flow_version}</span>{run.outcome_label && <span>· {run.outcome_label}</span>}<a className="ml-auto hover:text-foreground" href={"#/auto/rule/" + run.flow_id + "?run=" + run.id}>{t("misc:signals.viewInFlow")}</a></div>
          <ol className="flex flex-col gap-0.5">{(run.steps ?? []).map((s) => (
            <li key={s.seq} className="flex items-baseline gap-2 type-footnote"><span className="w-4 shrink-0 text-right font-mono tabular-nums text-tertiary">{s.seq}</span>{titles[run.flow_id]?.[s.node_id] ? <span className="max-w-[45%] shrink-0 truncate text-foreground" title={s.node_id} data-step-title>{titles[run.flow_id][s.node_id]}</span> : <span className="font-mono text-foreground">{s.node_id}</span>}
              <span className="min-w-0 flex-1 truncate">{s.error ? <Clamp text={s.error} lines={1} className="whitespace-normal text-destructive" /> : s.branch ? "→ " + s.branch : s.status === "skipped" ? t("misc:signals.skipped") : s.status === "waiting" ? t("misc:signals.waiting") : ""}</span><span className="shrink-0 tabular-nums">{ms(s.ms)}</span></li>))}</ol>
        </div>
      ))}
    </div>
  )
}
